//! TS-NS320W 系のカメラの SD 録画を、見る側 (管理者の画面) から再生・取り出す (0.5.13〜。`rec::Backend`)。
//!
//! 手順は `cam_sd` (ingest の Worker と同じ): 一覧は管理画面の `sdcard.cgi` (XML)、本体は `recdownload` (POST)。
//! どちらも HTTP Digest で、アカウントは RTSP と同じ (首振りの CGI と同じ)。宛先はこの PC の LAN の中のカメラ。
//! SD のファイルは約 4 分・約 100MB ごとの MP4 (H.264 + AAC、moov は末尾)。`Range` が効かず毎回丸ごと返るので、
//! 1 本ずつ一時フォルダに落としてから読む。
//!
//! - 一覧: `<カメラ名>/Schedule/<YYYYMMDD>/<HH>/` (スケジュール録画だけ。ingest と同じ)
//! - 再生: 頭のファイルを落とし、目次 (moov) から映像のサンプルを順に Annex B にして等倍で流す (キーフレームに
//!   SPS/PPS を付ける)。次のファイルは流している間に裏で落とす。音は流さない
//! - 取り出し: 重なるファイルを落とし、`cam_mp4::plan_clip` で切ってつなぐ (再エンコードなし。音も入る)
//!
//! 時刻はカメラの壁時計 (ファイル名の `YYYYMMDD_HHMMSS`)。`rec` と同じ `cam_idis::proto` の詰めた u32 で扱う。

use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cam_idis::fetch::Progress;
use cam_idis::proto;
use cam_mp4::{parse_moov, plan_clip, BoxHeader, Kind, Moov, Source, Track};
use cam_rtsp::digest::{self, Challenge};
use cam_sd::{list_path, parse_listing, safe_segment, wanted, Recording, DOWNLOAD_PATH};
use serde_json::{json, Value};

use crate::rec::{Backend, DlInfo, Pacer};

/// 管理画面の port の既定。テストと e2e の偽カメラだけ `ALC_CAM_HTTP_PORT` で変える (首振りと同じ)
const HTTP_PORT: u16 = 80;
const TIMEOUT: Duration = Duration::from_secs(15);
/// スケジュール録画だけを見る (ingest と同じ)
const KIND: &str = "Schedule";
/// 次のファイルが無いときの最後のファイルの長さの見込み (ingest と同じ)
const LAST_LEN_SECS: i64 = 5 * 60;
/// 再生で次のファイルを探しに先へ進む時間の上限
const SCAN_HOURS: i64 = 24;
/// カメラが混んでいる (503) ときに取り直すまでの待ち (秒)。最初は待たない
const BUSY_RETRY_SECS: [u64; 4] = [0, 2, 5, 10];
/// 一覧の応答の上限
const MAX_LIST: usize = 4 * 1024 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// SD の 1 本
#[derive(Debug, Clone, PartialEq, Eq)]
struct SdFile {
    date: String,
    hour: String,
    name: String,
    size: u64,
    /// 開始 (カメラの壁時計)
    start: u32,
}

/// `Schedule20261023_125448.mp4` → 2026-10-23 12:54:48
fn file_start(name: &str) -> Option<u32> {
    let stem = name.strip_suffix(".mp4")?;
    let (head, time) = stem.rsplit_once('_')?;
    let date = head.get(head.len().checked_sub(8)?..)?;
    proto::parse_time(&format!("{}-{}-{} {}:{}:{}", &date[..4], &date[4..6], &date[6..], time.get(..2)?, time.get(2..4)?, time.get(4..6)?))
        .filter(|_| time.len() == 6)
}

/// 開始の順に並べたファイルの終わり (次の開始。最後は見込み)
fn ends(files: &[SdFile]) -> Vec<u32> {
    (0..files.len()).map(|i| files.get(i + 1).map_or_else(|| proto::add_secs(files[i].start, LAST_LEN_SECS), |n| n.start)).collect()
}

fn ymd(v: u32) -> String {
    proto::fmt_time(v)[..10].replace('-', "")
}

fn hh(v: u32) -> String {
    format!("{:02}", proto::hour_of(v))
}

fn tmp_path() -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("alc-cam-sd-{}-{n}.mp4.part", std::process::id()))
}

/// 消し忘れない一時ファイル
struct Tmp(PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// カメラの管理画面 (HTTP、Digest)。1 要求 1 接続
struct Http {
    host: String,
    port: u16,
    user: String,
    pass: String,
    challenge: Mutex<Option<Challenge>>,
    nc: AtomicU32,
    cnonce: String,
}

/// 応答の頭
struct Head {
    status: u16,
    www_authenticate: Vec<String>,
    content_length: Option<u64>,
    chunked: bool,
}

impl Http {
    fn request(&self, method: &str, path: &str, body: &[u8]) -> Vec<u8> {
        let host = if self.port == 80 { self.host.clone() } else { format!("{}:{}", self.host, self.port) };
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
        if !body.is_empty() {
            // 管理画面 (axios) と同じ。ingest の Worker もこれで送っている (XML の Content-Type だと 503、JSON だと 400)
            req += "Content-Type: application/x-www-form-urlencoded\r\n";
        }
        if let Some(ch) = self.challenge.lock().ok().and_then(|c| c.clone()) {
            let nc = self.nc.fetch_add(1, Ordering::Relaxed) + 1;
            req += &format!("Authorization: {}\r\n", digest::authorization(&ch, method, path, &self.user, &self.pass, nc, &self.cnonce));
        }
        req += "\r\n";
        let mut out = req.into_bytes();
        out.extend_from_slice(body);
        out
    }

    /// 送って頭まで読み、本文は `sink` へ流す (最初の 401 だけはチャレンジを取り直して送り直す)。文言に宛先・資格情報は入れない
    fn call(&self, method: &str, path: &str, body: &[u8], sink: &mut dyn FnMut(&[u8]) -> Result<(), String>) -> Result<u16, String> {
        let mut retried = false;
        loop {
            let addr = (self.host.as_str(), self.port).to_socket_addrs().ok().and_then(|mut a| a.next()).ok_or("カメラの名前を引けません")?;
            let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| format!("カメラの管理画面に繋がりません ({})", e.kind()))?;
            s.set_read_timeout(Some(TIMEOUT)).map_err(|e| e.to_string())?;
            s.set_write_timeout(Some(TIMEOUT)).map_err(|e| e.to_string())?;
            s.write_all(&self.request(method, path, body)).map_err(|e| format!("カメラへの送信に失敗 ({})", e.kind()))?;
            let (head, rest) = read_head(&mut s)?;
            if head.status == 401 && !retried {
                let next = head.www_authenticate.iter().filter_map(|v| digest::parse(v)).max_by_key(|c| matches!(c, Challenge::Digest { .. }));
                if let Ok(mut c) = self.challenge.lock() {
                    *c = next;
                }
                self.nc.store(0, Ordering::Relaxed);
                retried = true;
                continue;
            }
            if head.status != 200 {
                return Ok(head.status);
            }
            read_body(&mut s, &head, rest, sink)?;
            return Ok(200);
        }
    }

    fn get_text(&self, path: &str) -> Result<String, String> {
        let mut buf = Vec::new();
        let status = self.call("GET", path, b"", &mut |b| {
            if buf.len() + b.len() > MAX_LIST {
                return Err("一覧が大きすぎます".into());
            }
            buf.extend_from_slice(b);
            Ok(())
        })?;
        match status {
            200 => Ok(String::from_utf8_lossy(&buf).into_owned()),
            401 => Err("カメラにログインできません (ユーザー名かパスワードが違う可能性)".into()),
            s => Err(format!("カメラの SD の一覧が読めません (HTTP {s})")),
        }
    }
}

/// 頭を読む。頭の後ろに読みすぎた本文を返す
fn read_head(s: &mut impl Read) -> Result<(Head, Vec<u8>), String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 64 * 1024 {
            return Err("カメラの応答の頭が長すぎます".into());
        }
        let n = s.read(&mut chunk).map_err(|e| format!("カメラからの受信に失敗 ({})", e.kind()))?;
        if n == 0 {
            return Err("カメラが応答を返さずに切りました".into());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let text = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = text.split("\r\n");
    let status = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).ok_or("カメラの応答が読めません")?;
    let mut head = Head { status, www_authenticate: Vec::new(), content_length: None, chunked: false };
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        match k.as_str() {
            "www-authenticate" => head.www_authenticate.push(v.to_string()),
            "content-length" => head.content_length = v.parse().ok(),
            "transfer-encoding" => head.chunked = v.to_ascii_lowercase().contains("chunked"),
            _ => {}
        }
    }
    Ok((head, buf[end + 4..].to_vec()))
}

/// 本文を `sink` へ (Content-Length / chunked / 切れるまで)
fn read_body(s: &mut impl Read, head: &Head, rest: Vec<u8>, sink: &mut dyn FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> {
    let rd = |s: &mut dyn Read, b: &mut [u8]| s.read(b).map_err(|e| format!("カメラからの受信に失敗 ({})", e.kind()));
    let mut chunk = vec![0u8; 64 * 1024];
    if head.chunked {
        let mut r = rest.chain(s);
        loop {
            let mut line = Vec::new();
            loop {
                let mut b = [0u8; 1];
                if rd(&mut r, &mut b)? == 0 {
                    return Err("カメラの応答が途中で切れました".into());
                }
                if b[0] == b'\n' {
                    break;
                }
                line.push(b[0]);
            }
            let size_hex = String::from_utf8_lossy(&line).trim().split(';').next().unwrap_or("").to_string();
            let mut left = u64::from_str_radix(&size_hex, 16).map_err(|_| "カメラの応答 (chunked) が読めません")?;
            if left == 0 {
                return Ok(());
            }
            while left > 0 {
                let want = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                let n = rd(&mut r, &mut chunk[..want])?;
                if n == 0 {
                    return Err("カメラの応答が途中で切れました".into());
                }
                sink(&chunk[..n])?;
                left -= n as u64;
            }
            let mut crlf = [0u8; 2];
            r.read_exact(&mut crlf).map_err(|_| "カメラの応答が途中で切れました")?;
        }
    }
    let mut got = rest.len() as u64;
    if !rest.is_empty() {
        sink(&rest)?;
    }
    loop {
        if head.content_length.is_some_and(|n| got >= n) {
            return Ok(());
        }
        let n = rd(s, &mut chunk)?;
        if n == 0 {
            return match head.content_length {
                Some(_) => Err("カメラの応答が途中で切れました".into()),
                None => Ok(()),
            };
        }
        sink(&chunk[..n])?;
        got += n as u64;
    }
}

/// ローカルのファイルの一番外の箱を辿って moov を読む (カメラの録画は moov が末尾)
fn read_moov(path: &Path) -> Result<Moov, String> {
    let mut f = File::open(path).map_err(|e| format!("一時ファイルが読めません: {e}"))?;
    let size = f.metadata().map_err(|e| e.to_string())?.len();
    let mut pos = 0u64;
    for _ in 0..64 {
        if pos + 8 > size {
            break;
        }
        let mut head = vec![0u8; 16.min(usize::try_from(size - pos).unwrap_or(16))];
        f.seek(SeekFrom::Start(pos)).and_then(|_| f.read_exact(&mut head)).map_err(|e| e.to_string())?;
        let h = BoxHeader::parse(&head).map_err(|e| e.0)?;
        let box_size = if h.size == 0 { size - pos } else { h.size };
        if &h.kind == b"moov" {
            let mut buf = vec![0u8; usize::try_from(box_size).map_err(|e| e.to_string())?];
            f.seek(SeekFrom::Start(pos)).and_then(|_| f.read_exact(&mut buf)).map_err(|e| e.to_string())?;
            return parse_moov(&buf).map_err(|e| e.0);
        }
        if box_size < 8 {
            break;
        }
        pos += box_size;
    }
    Err("録画ファイルに目次 (moov) がありません".into())
}

pub struct Sd {
    http: Arc<Http>,
    /// SD のいちばん上のフォルダ (カメラ名)。最初に一覧が読めたら決まる (読めなければ SD の無いカメラとして何も出さない)
    root: Arc<OnceLock<String>>,
}

impl Sd {
    /// RTSP の資格情報で管理画面 (port 80) に繋ぐ。SD の一覧が読めるかは裏で確かめる (読めたら caps が出る)
    pub fn new(rtsp_url: &str) -> Option<Sd> {
        let port = std::env::var("ALC_CAM_HTTP_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(HTTP_PORT);
        let (host, _) = cam_rtsp::target(rtsp_url).ok()?;
        let u = cam_rtsp::parse_url(rtsp_url).ok()?;
        if u.pass.is_empty() {
            return None;
        }
        let cnonce = format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        let http = Arc::new(Http { host, port, user: u.user, pass: u.pass, challenge: Mutex::new(None), nc: AtomicU32::new(0), cnonce });
        let sd = Sd { http, root: Arc::new(OnceLock::new()) };
        let (http, root) = (sd.http.clone(), sd.root.clone());
        thread::spawn(move || {
            // カメラの起き上がりを待って何度か見る (SD の無いカメラ・別の機種なら諦める)
            for wait in [0, 10, 30, 60] {
                thread::sleep(Duration::from_secs(wait));
                if let Ok(r) = probe(&http) {
                    let _ = root.set(r);
                    return;
                }
            }
        });
        Some(sd)
    }

    #[cfg(test)]
    fn with(http: Http, root: &str) -> Sd {
        let r = OnceLock::new();
        let _ = r.set(root.to_string());
        Sd { http: Arc::new(http), root: Arc::new(r) }
    }

    fn root(&self) -> Result<&str, String> {
        self.root.get().map(String::as_str).ok_or_else(|| "カメラの SD が読めません".into())
    }

    fn dirs(&self, dir: &str) -> Result<Vec<String>, String> {
        Ok(parse_listing(&self.http.get_text(&list_path(dir))?).dirs.into_iter().filter(|d| safe_segment(d)).collect())
    }

    /// その時のフォルダの閉じたファイル (開始の順)
    fn files(&self, date: &str, hour: &str) -> Result<Vec<SdFile>, String> {
        let dir = format!("{}/{KIND}/{date}/{hour}", self.root()?);
        let mut out: Vec<SdFile> = parse_listing(&self.http.get_text(&list_path(&dir))?)
            .files
            .into_iter()
            .filter(|f| wanted(&f.name) && f.name.ends_with(".mp4") && safe_segment(&f.name))
            .filter_map(|f| Some(SdFile { start: file_start(&f.name)?, date: date.into(), hour: hour.into(), name: f.name, size: f.size }))
            .collect();
        out.sort_by_key(|f| f.start);
        Ok(out)
    }

    /// `[from, to)` の前後のファイル (1 時間前から `to` の時まで。開始の順)
    fn files_between(&self, from: u32, to: u32) -> Result<Vec<SdFile>, String> {
        let mut out = Vec::new();
        let mut t = proto::add_secs(from, -3600) & !((1 << 12) - 1); // その時の 0 分 0 秒
        while t <= to {
            out.extend(self.files(&ymd(t), &hh(t))?);
            t = proto::add_secs(t, 3600);
        }
        out.dedup_by(|a, b| a.name == b.name);
        Ok(out)
    }

    /// `t` より後に始まる最初のファイル (先の時間へ [`SCAN_HOURS`] まで探す)
    fn after(&self, t: u32) -> Result<Option<SdFile>, String> {
        let mut at = t;
        for _ in 0..SCAN_HOURS / 2 {
            let to = proto::add_secs(at, 2 * 3600);
            if let Some(f) = self.files_between(proto::add_secs(at, 1), to)?.into_iter().find(|f| f.start > t) {
                return Ok(Some(f));
            }
            at = to;
        }
        Ok(None)
    }

    /// 1 本を `path` に落とす。`progress(バイト)` が false なら止める。カメラが混んでいる (503。API は同時 3 本まで、
    /// ingest の自動の切り出しと重なることがある) ときは少し待って取り直す
    fn fetch(&self, f: &SdFile, path: &Path, progress: &mut dyn FnMut(u64) -> bool) -> Result<(), String> {
        let rec = Recording { camera: self.root()?, kind: KIND, date: &f.date, hour: &f.hour, name: &f.name };
        let body = cam_sd::download_body(&rec.sd_path());
        let mut status = 0;
        for wait in BUSY_RETRY_SECS {
            thread::sleep(Duration::from_secs(wait));
            let mut w = BufWriter::new(File::create(path).map_err(|e| format!("一時ファイルを作れません: {e}"))?);
            let mut got = 0u64;
            status = self.http.call("POST", DOWNLOAD_PATH, body.as_bytes(), &mut |b| {
                w.write_all(b).map_err(|e| format!("一時ファイルに書けません: {e}"))?;
                got += b.len() as u64;
                if progress(got) {
                    Ok(())
                } else {
                    Err(cam_idis::fetch::CANCELLED.into())
                }
            })?;
            w.flush().map_err(|e| e.to_string())?;
            if status != 503 {
                break;
            }
            if !progress(0) {
                return Err(cam_idis::fetch::CANCELLED.into());
            }
        }
        match status {
            200 => Ok(()),
            503 => Err("カメラが混んでいて録画を落とせません (HTTP 503)。少し待ってからもう一度試してください".into()),
            s => Err(format!("カメラから録画を落とせません (HTTP {s})")),
        }
    }

    /// 裏で 1 本落とす (再生で次のファイルを先に用意する)
    fn prefetch(self: &Arc<Self>, f: SdFile) -> JoinHandle<Result<Tmp, String>> {
        let sd = self.clone();
        thread::spawn(move || {
            let tmp = Tmp(tmp_path());
            sd.fetch(&f, &tmp.0, &mut |_| true)?;
            Ok(tmp)
        })
    }
}

/// SD の一覧が読めるか (いちばん上のフォルダが 1 つ)
fn probe(http: &Http) -> Result<String, String> {
    let dirs: Vec<String> = parse_listing(&http.get_text(&list_path(""))?).dirs.into_iter().filter(|d| safe_segment(d)).collect();
    match dirs.as_slice() {
        [one] => Ok(one.clone()),
        _ => Err("SD のフォルダ (カメラ名) が特定できません".into()),
    }
}

/// `Arc<Sd>` を `Backend` として使う (再生の先読みで自分を別スレッドへ渡すため)
pub struct SdBackend(pub Arc<Sd>);

impl Sd {
    pub fn into_backend(self) -> SdBackend {
        SdBackend(Arc::new(self))
    }
}

impl Backend for SdBackend {
    fn caps(&self) -> Option<Value> {
        self.0.root.get().map(|_| json!({ "source": "sd" }))
    }

    fn days(&self) -> Result<Vec<String>, String> {
        let root = self.0.root()?.to_string();
        let mut days: Vec<String> = self.0.dirs(&format!("{root}/{KIND}"))?.into_iter().filter(|d| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit())).collect();
        days.sort_unstable_by(|a, b| b.cmp(a));
        Ok(days.iter().map(|d| format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..])).collect())
    }

    fn hours(&self, day: u32) -> Result<Vec<bool>, String> {
        let root = self.0.root()?.to_string();
        let hours: Vec<usize> = self.0.dirs(&format!("{root}/{KIND}/{}", ymd(day)))?.iter().filter_map(|h| h.parse().ok()).collect();
        Ok((0..24).map(|h| hours.contains(&h)).collect())
    }

    fn play(&self, from: u32, out: &mut Pacer) -> Result<(), String> {
        let sd = &self.0;
        // 頭のファイル: `from` を含むもの、無ければ後の最初のもの
        let first = {
            let files = sd.files_between(from, proto::add_secs(from, 3600))?;
            let e = ends(&files);
            match (0..files.len()).find(|&i| e[i] > from) {
                Some(i) => files[i].clone(),
                None => sd.after(from)?.ok_or("その時刻から後に録画がありません")?,
            }
        };
        if !out.note("カメラの SD から録画を読み込んでいます…") {
            return Ok(());
        }
        let mut cursor = from;
        let mut current = Some((first.clone(), sd.prefetch(first)));
        while let Some((f, job)) = current.take() {
            let tmp = job.join().map_err(|_| "読み込みのスレッドが止まりました")??;
            if out.stopped() {
                return Ok(());
            }
            // 次のファイルを流している間に用意する
            current = sd.after(f.start)?.map(|n| (n.clone(), sd.prefetch(n)));
            if !play_file(&tmp.0, f.start, cursor, out)? {
                return Ok(());
            }
            if let Some((n, _)) = &current {
                cursor = n.start;
            }
        }
        Ok(())
    }

    fn download(&self, from: u32, to: u32, path: &Path, progress: &mut dyn FnMut(&Progress) -> bool) -> Result<DlInfo, String> {
        let sd = &self.0;
        let files = sd.files_between(from, to)?;
        let e = ends(&files);
        let picked: Vec<&SdFile> = files.iter().zip(&e).filter(|(f, end)| f.start <= to && **end > from).map(|(f, _)| f).collect();
        if picked.is_empty() {
            return Err("その時間帯の録画が SD にありません".into());
        }
        let mut tmps = Vec::new();
        let mut total = 0u64;
        for f in &picked {
            let tmp = Tmp(tmp_path());
            let base = total;
            sd.fetch(f, &tmp.0, &mut |got| progress(&Progress { time: f.start, frames: 0, bytes: base + got }))?;
            total += fs::metadata(&tmp.0).map_err(|e| e.to_string())?.len();
            tmps.push(tmp);
        }
        let moovs: Vec<Moov> = tmps.iter().map(|t| read_moov(&t.0)).collect::<Result<_, _>>()?;
        let ms = |v: u32| proto::to_secs(v) * 1000;
        let sources: Vec<Source> = picked.iter().zip(&moovs).map(|(f, m)| Source { start_ms: ms(f.start), moov: m }).collect();
        let clip = plan_clip(&sources, ms(from), ms(proto::add_secs(to, 1))).map_err(|e| e.0)?;
        let mut w = BufWriter::new(File::create(path).map_err(|e| format!("一時ファイルを作れません: {e}"))?);
        w.write_all(&clip.head).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 256 * 1024];
        for r in &clip.ranges {
            let mut src = File::open(&tmps[r.source].0).map_err(|e| e.to_string())?;
            src.seek(SeekFrom::Start(r.offset)).map_err(|e| e.to_string())?;
            let mut left = r.len;
            while left > 0 {
                let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                let n = src.read(&mut buf[..want]).map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("録画ファイルが途中で切れています".into());
                }
                w.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                left -= n as u64;
            }
        }
        w.flush().map_err(|e| e.to_string())?;
        let first = proto::from_secs(clip.actual_from_ms.div_euclid(1000));
        let last = proto::from_secs(clip.actual_to_ms.div_euclid(1000));
        let frames = moovs.iter().filter_map(|m| m.track(Kind::Video)).map(|t| t.samples.len() as u64).sum();
        let compact = |v: u32| proto::fmt_time(v).replace(['-', ':'], "").replace(' ', "-");
        let name = format!("{}_{}_{}.mp4", sd.root()?, compact(first), compact(last));
        Ok(DlInfo { name, first, last, frames, gaps: 0 })
    }
}

/// 落としたファイル 1 本の映像を、`from` の直前のキーフレームから等倍で流す。止めるなら false
fn play_file(path: &Path, start: u32, from: u32, out: &mut Pacer) -> Result<bool, String> {
    let moov = read_moov(path)?;
    let track: &Track = moov.track(Kind::Video).ok_or("映像のトラックがありません")?;
    let cfg = track.avc_config().ok_or("H.264 の設定 (avcC) が読めません")?;
    let ts = u64::from(track.timescale.max(1));
    let at = |dts: u64| proto::add_secs(start, i64::try_from(dts / ts).unwrap_or(0));
    let skip = proto::to_secs(from) - proto::to_secs(start);
    let first = track
        .samples
        .iter()
        .enumerate()
        .rfind(|(_, s)| s.sync && i64::try_from(s.dts / ts).unwrap_or(0) <= skip)
        .map_or(0, |(i, _)| i);
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    let mut prev: Option<u64> = None;
    for s in &track.samples[first..] {
        buf.resize(s.size as usize, 0);
        f.seek(SeekFrom::Start(s.offset)).and_then(|_| f.read_exact(&mut buf)).map_err(|e| format!("録画ファイルが読めません: {e}"))?;
        let dur_ms = prev.map_or(0, |p| u32::try_from(s.dts.saturating_sub(p) * 1000 / ts).unwrap_or(u32::MAX));
        prev = Some(s.dts);
        if !out.frame(s.sync, Track::annex_b(&cfg, &buf, s.sync), dur_ms, at(s.dts)) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn file_names_to_wall_clock() {
        assert_eq!(proto::fmt_time(file_start("Schedule20261023_125448.mp4").unwrap()), "2026-10-23 12:54:48");
        assert_eq!(file_start("Schedule20261023_1254.mp4"), None);
        assert_eq!(file_start("x.jpg"), None);
        let f = |s: &str| SdFile { date: String::new(), hour: String::new(), name: String::new(), size: 0, start: proto::parse_time(s).unwrap() };
        let e = ends(&[f("2026-10-23 12:00:00"), f("2026-10-23 12:04:00")]);
        assert_eq!(e.iter().map(|v| proto::fmt_time(*v)).collect::<Vec<_>>(), ["2026-10-23 12:04:00", "2026-10-23 12:09:00"]);
    }

    #[test]
    fn reads_content_length_chunked_and_close_bodies() {
        let mut out = Vec::new();
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloEXTRA";
        let mut r = &raw[..];
        let (h, rest) = read_head(&mut r).unwrap();
        read_body(&mut r, &h, rest, &mut |b| {
            out.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        // 頭と一緒に読みすぎた分は Content-Length で切らない (1 要求 1 接続なので後ろは来ない)
        assert!(out.starts_with(b"hello"));

        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=1\r\nde\r\n0\r\n\r\n";
        let mut r = &raw[..];
        let (h, rest) = read_head(&mut r).unwrap();
        let mut out = Vec::new();
        read_body(&mut r, &h, rest, &mut |b| {
            out.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(out, b"abcde");

        let raw = b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"x\", nonce=\"n\", qop=\"auth\"\r\n\r\n";
        let mut r = &raw[..];
        let (h, _) = read_head(&mut r).unwrap();
        assert_eq!((h.status, h.www_authenticate.len()), (401, 1));
        assert!(read_head(&mut &b"HTTP/1.1 200 OK\r\n"[..]).is_err(), "頭の途中で切れた");
    }

    /// 偽の H.264 の 1 枚 (キーなら SPS/PPS/IDR)
    fn es(key: bool) -> Vec<u8> {
        if key {
            vec![0, 0, 0, 1, 0x67, 0x42, 0, 0x1e, 0xab, 0xcd, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, 0, 0, 0, 1, 0x65, 0x88, 0x80, 0x40]
        } else {
            vec![0, 0, 0, 1, 0x41, 0x9a, 0x02]
        }
    }

    /// `secs` 秒・5fps (1 秒ごとにキー) の MP4 (moov は末尾。カメラの録画と同じ)
    pub(crate) fn mp4(secs: u32) -> Vec<u8> {
        let mut sink = cam_idis::sink::Mp4Sink::new(std::io::Cursor::new(Vec::new()));
        for i in 0..secs * 5 {
            sink.push(&es(i % 5 == 0), i * 200, (1920, 1080)).unwrap();
        }
        sink.finish().unwrap().into_inner()
    }

    /// 偽の TS-NS320W (認証なし)。2026-12-11 の 08:00:00 と 08:00:02 に 2 秒ずつ、10:00:00 に 2 秒 (9 時は無い)
    pub(crate) fn fake_sd_camera() -> u16 {
        use std::net::TcpListener;
        let files: Vec<(&str, &str, Vec<u8>)> = vec![
            ("08", "Schedule20261211_080000.mp4", mp4(2)),
            ("08", "Schedule20261211_080002.mp4", mp4(2)),
            ("08", "Schedule20261211_080004_!.mp4", Vec::new()), // 書き込み途中は見ない
            ("10", "Schedule20261211_100000.mp4", mp4(2)),
        ];
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = s.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let req = String::from_utf8_lossy(&buf).into_owned();
                let line = req.lines().next().unwrap_or("").to_string();
                let reply = |s: &mut TcpStream, body: &[u8]| {
                    let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes());
                    let _ = s.write_all(body);
                };
                if let Some(dir) = line.split("dir=").nth(1).map(|d| d.split('&').next().unwrap_or("").to_string()) {
                    let xml = match dir.as_str() {
                        "" => r#"<SDCard><Dir name="TS-NS320W-55" path="/TS-NS320W-55/"></Dir></SDCard>"#.to_string(),
                        "TS-NS320W-55/Schedule" => r#"<SDCard><Dir name="20261211" path="x"></Dir></SDCard>"#.to_string(),
                        "TS-NS320W-55/Schedule/20261211" => r#"<SDCard><Dir name="08" path="x"></Dir><Dir name="10" path="x"></Dir></SDCard>"#.to_string(),
                        d => {
                            let hour = d.rsplit('/').next().unwrap_or("");
                            let items: String = files
                                .iter()
                                .filter(|(h, _, _)| d.starts_with("TS-NS320W-55/Schedule/20261211/") && *h == hour)
                                .map(|(_, n, b)| format!("<File><Name>{n}</Name><Size>{}</Size></File>", b.len()))
                                .collect();
                            format!("<SDCard>{items}</SDCard>")
                        }
                    };
                    reply(&mut s, xml.as_bytes());
                } else if line.starts_with("POST") && !req.contains("Content-Type: application/x-www-form-urlencoded") {
                    // 本物は管理画面と違う Content-Type の recdownload に 503 を返す
                    let _ = s.write_all(b"HTTP/1.0 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n");
                } else if line.starts_with("POST") {
                    // 本文 (XML) の中のファイル名を探す
                    let mut body = buf.clone();
                    while !files.iter().any(|(_, n, _)| String::from_utf8_lossy(&body).contains(n)) {
                        let n = s.read(&mut chunk).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&chunk[..n]);
                    }
                    let text = String::from_utf8_lossy(&body);
                    match files.iter().find(|(_, n, _)| text.contains(&format!("/{n}<"))) {
                        // 本物は Content-Length の無い HTTP/1.0 で返して切る
                        Some((_, _, b)) => {
                            let _ = s.write_all(b"HTTP/1.0 200 OK\r\nContent-Type: application/octet-stream\r\n\r\n");
                            let _ = s.write_all(b);
                        }
                        None => {
                            let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                        }
                    }
                }
            }
        });
        port
    }

    pub(crate) fn sd_for(port: u16) -> Sd {
        let http = Http { host: "127.0.0.1".into(), port, user: "admin".into(), pass: "pw".into(), challenge: Mutex::new(None), nc: AtomicU32::new(0), cnonce: "c".into() };
        Sd::with(http, "TS-NS320W-55")
    }

    #[test]
    fn lists_and_downloads_from_the_sd() {
        let b = sd_for(fake_sd_camera()).into_backend();
        assert_eq!(b.caps(), Some(json!({"source": "sd"})));
        assert_eq!(b.days().unwrap(), ["2026-12-11"]);
        let day = proto::parse_date("2026-12-11").unwrap();
        let hours: Vec<usize> = b.hours(day).unwrap().iter().enumerate().filter(|(_, h)| **h).map(|(h, _)| h).collect();
        assert_eq!(hours, [8, 10]);

        // 2 本にまたがる 08:00:01〜08:00:03 を切ってつなぐ
        let out = Tmp(tmp_path());
        let mut seen = Vec::new();
        let info = b
            .download(proto::parse_time("2026-12-11 08:00:01").unwrap(), proto::parse_time("2026-12-11 08:00:03").unwrap(), &out.0, &mut |p| {
                seen.push(p.bytes);
                true
            })
            .unwrap();
        assert!(seen.windows(2).all(|w| w[0] <= w[1]) && !seen.is_empty());
        assert!(info.name.starts_with("TS-NS320W-55_20261211-08000"), "{}", info.name);
        let moov = read_moov(&out.0).unwrap();
        let v = moov.track(Kind::Video).unwrap();
        assert!(v.samples.len() >= 10 && v.samples[0].sync, "{} 枚", v.samples.len());
        assert!(proto::fmt_time(info.first).as_str() <= "2026-12-11 08:00:01");

        assert!(b.download(proto::parse_time("2026-12-11 09:00:00").unwrap(), proto::parse_time("2026-12-11 09:30:00").unwrap(), &out.0, &mut |_| true).is_err());
    }
}
