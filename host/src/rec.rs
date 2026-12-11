//! 見る側 (管理者の画面) から、このカメラの録画を IDIS の NVR から再生して見る (0.5.11〜)。
//!
//! このカメラが NVR のチャンネル (RTSP の path が `trackID=N`) のときだけ使える。NVR の宛先・ユーザー名・パスワードは
//! 自分の RTSP の URL のもの (DirectIP は RTSP と同じアカウント、port 8016)、チャンネルは CH N (0 始まりで N-1)。
//! 合図は首振りと同じデータチャネル `ptz` の `type: "rec"` (形は docs/host-protocol.md の「録画の再生」)。
//!
//! 再生はその見る人の映像だけを NVR のフレームに切り替える (`hub::Hub::set_rec`。他の見る人はライブのまま)。
//! フレームは NVR のミリ秒カウンタどおりの速さ (等倍) で流す。録画の途切れは `cam_idis::fetch::Reader` が飛ばす。
//! 見る人ごとに NVR への接続を 1 本持ち、ライブに戻す・離れる・終わりまで来たら閉じる。
//!
//! 取り出し (0.5.12〜): `download` で指定の時間帯を MP4 にし (一時フォルダ。`cam_idis::fetch::fetch`)、できたら
//! 同じデータチャネルにバイナリで少しずつ流す (見る側が組み立てて保存する)。SCTP の空きがある分だけ送り、
//! 受け取れなかった塊は次の巡に送り直す ([`Rec::pump`])。見る人ごとに 1 本。離れる・取り消すと一時ファイルを消す。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use cam_idis::fetch::{self, Reader, MAX_CAMS};
use cam_idis::proto;
use cam_idis::session;
use serde_json::{json, Value};

use crate::hub::Frame;
use crate::idis::{self, Config};

const DIRECTIP_PORT: u16 = 8016;
/// 再生を頼まれた時刻からこれだけ先まで流す (それより先は頼み直す)
const PLAY_SPAN_SECS: i64 = 6 * 3600;
/// 前後のフレームから長さがわからないとき・途切れを跨いだときの 1 枚の長さ (5fps)
const DEFAULT_FRAME_MS: u32 = 200;
/// 再生の位置を見る側へ知らせる間隔
const POS_EVERY: Duration = Duration::from_secs(1);
/// 一時ファイルの通し番号 (プロセスの中で重ならないように)
static DL_SEQ: AtomicU64 = AtomicU64::new(0);
/// 取り出しで 1 回に頼める長さの上限
const MAX_DOWNLOAD_SECS: i64 = 2 * 3600;
/// データチャネルへ 1 通で送る大きさ (SCTP の 1 通の上限より十分小さく)
const CHUNK: usize = 16 * 1024;
/// 1 巡で送る上限 (映像・音の巡を止めない)
const PUMP_PER_STEP: usize = 512 * 1024;

/// main へ返すもの
#[derive(Debug)]
pub enum RecOut {
    /// その見る人のデータチャネル `ptz` へ
    Text { viewer_id: String, text: String },
    /// その見る人の映像へ (`Hub::on_rec_frame`)
    Frame { viewer_id: String, frame: Frame },
    /// 再生が終わった (録画の終わり・失敗)。その見る人の映像をライブに戻す
    Live { viewer_id: String },
    /// 録画を見られると分かった (SD の一覧が読めた)。全員へ caps を送り、以後の caps にも入れる
    Caps { text: String },
}

/// RTSP の URL → NVR の接続先とチャンネル。NVR のチャンネルでなければ None
fn target(rtsp_url: &str) -> Option<(Config, u32)> {
    let u = cam_rtsp::parse_url(rtsp_url).ok()?;
    let (host, _) = cam_rtsp::target(rtsp_url).ok()?;
    let n = track_id(&u.uri)?;
    if n == 0 || n as usize > MAX_CAMS || u.pass.is_empty() {
        return None;
    }
    let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host };
    let c = Config {
        nvr: format!("{host}:{DIRECTIP_PORT}"),
        user: if u.user.is_empty() { "admin".into() } else { u.user.clone() },
        password_sha256: session::password_hash(&u.pass),
        out_dir: None,
        cameras: Vec::new(),
    };
    Some((c, n - 1))
}

/// path の `trackID=N` (1 始まり)
fn track_id(uri: &str) -> Option<u32> {
    let i = uri.to_ascii_lowercase().find("trackid=")?;
    let digits: String = uri[i + 8..].chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

pub(crate) enum Ev {
    Frame(Frame),
    Pos(String),
    /// 待っている間の知らせ (見る側の文言)
    Note(String),
    End(String),
}

/// 取り出した MP4 の見出しに使う中身
pub(crate) struct DlInfo {
    pub name: String,
    pub first: u32,
    pub last: u32,
    pub frames: u64,
    pub gaps: u32,
}

/// 録画の出どころ (IDIS の NVR / TS-NS320W の SD)。時刻はどちらも録画機の壁時計 (`cam_idis::proto` の詰めた u32)
pub(crate) trait Backend: Send + Sync {
    /// 見る側へ出す caps (`type: "rec", event: "caps"` の残りの欄)。まだ分からなければ None
    fn caps(&self) -> Option<Value>;
    /// 録画のある日 (`YYYY-MM-DD`、新しい順)
    fn days(&self) -> Result<Vec<String>, String>;
    /// その日の 0〜23 時の録画の有無 (24 個)
    fn hours(&self, day: u32) -> Result<Vec<bool>, String>;
    /// `from` から等倍で流す (`out` が速さと止める合図を持つ)
    fn play(&self, from: u32, out: &mut Pacer) -> Result<(), String>;
    /// `[from, to]` を MP4 にして `path` に書く
    fn download(&self, from: u32, to: u32, path: &Path, progress: &mut dyn FnMut(&fetch::Progress) -> bool) -> Result<DlInfo, String>;
}

/// 再生のフレームを等倍で送る (前のフレームからの長さを足した時刻まで待つ)
pub(crate) struct Pacer<'a> {
    tx: &'a SyncSender<Ev>,
    stop: &'a AtomicBool,
    t0: Instant,
    out_ms: u64,
    last_pos: Option<Instant>,
    started: bool,
}

impl Pacer<'_> {
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// 1 フレーム。`dur_ms` は前のフレームからの長さ (最初は無視)。`time` はそのフレームの録画の時刻。止めるなら false
    pub fn frame(&mut self, key: bool, data: Vec<u8>, dur_ms: u32, time: u32) -> bool {
        if self.started {
            self.out_ms += u64::from(if dur_ms == 0 || dur_ms > 1000 { DEFAULT_FRAME_MS } else { dur_ms });
        }
        self.started = true;
        let due = self.t0 + Duration::from_millis(self.out_ms);
        while let Some(wait) = due.checked_duration_since(Instant::now()) {
            if self.stopped() {
                return false;
            }
            thread::sleep(wait.min(Duration::from_millis(50)));
        }
        if self.stopped() || self.tx.send(Ev::Frame(Frame { key, ts: self.out_ms * 90, data: data.into() })).is_err() {
            return false;
        }
        if self.last_pos.is_none_or(|t| t.elapsed() >= POS_EVERY) {
            self.last_pos = Some(Instant::now());
            return self.tx.send(Ev::Pos(proto::fmt_time(time))).is_ok();
        }
        true
    }

    /// 待っている間の知らせ (SD のファイルを読み込み中など)。止めるなら false
    pub fn note(&mut self, message: &str) -> bool {
        !self.stopped() && self.tx.send(Ev::Note(message.to_string())).is_ok()
    }
}

/// IDIS の NVR のチャンネル
struct Idis {
    config: Config,
    cam: u32,
}

impl Backend for Idis {
    fn caps(&self) -> Option<Value> {
        Some(json!({ "channel": self.cam + 1 }))
    }

    fn days(&self) -> Result<Vec<String>, String> {
        let mut s = idis::connect(&self.config)?;
        let days = fetch::list_days(&mut s)?;
        Ok(days.iter().rev().filter(|d| d.cams.contains(&self.cam)).map(|d| date(d.day)).collect())
    }

    fn hours(&self, day: u32) -> Result<Vec<bool>, String> {
        let mut s = idis::connect(&self.config)?;
        let hours = fetch::list_day(&mut s, day)?.unwrap_or_default();
        Ok((0..24).map(|h| hours.get(h).is_some_and(|c| c.contains(&self.cam))).collect())
    }

    fn play(&self, from: u32, out: &mut Pacer) -> Result<(), String> {
        let mut s = idis::connect(&self.config)?;
        let mut r = Reader::start(&mut s, self.cam, from, proto::add_secs(from, PLAY_SPAN_SECS))?;
        let mut last_ms = None::<u32>;
        while let Some(batch) = r.next_batch(&mut s)? {
            for f in batch {
                let d = last_ms.map_or(0, |p| f.ms.wrapping_sub(p));
                last_ms = Some(f.ms);
                if !out.frame(f.key, f.es, d, f.time) {
                    return Ok(());
                }
            }
            if out.stopped() {
                return Ok(());
            }
        }
        Ok(())
    }

    fn download(&self, from: u32, to: u32, path: &Path, progress: &mut dyn FnMut(&fetch::Progress) -> bool) -> Result<DlInfo, String> {
        let mut s = idis::connect(&self.config)?;
        let file = File::create(path).map_err(|e| format!("一時ファイルを作れません: {e}"))?;
        let (sum, w) = fetch::fetch(&mut s, self.cam, from, to, BufWriter::new(file), progress)?;
        drop(w);
        let name = format!("CH{}_{}_{}.mp4", self.cam + 1, compact(sum.first), compact(sum.last));
        Ok(DlInfo { name, first: sum.first, last: sum.last, frames: sum.frames, gaps: sum.gaps })
    }
}

/// 見る人 1 人ぶんの再生 (止めると NVR への接続を閉じる)
struct Play {
    rx: Receiver<Ev>,
    stop: Arc<AtomicBool>,
}

impl Drop for Play {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 見る側からの頼み
#[derive(Debug, PartialEq)]
enum Cmd {
    Days,
    Day(u32),
    Play(u32),
    Live,
    Download(u32, u32),
    DownloadCancel,
}

fn parse(text: &str) -> Option<Result<Cmd, String>> {
    let v = serde_json::from_str::<Value>(text).ok()?;
    if v.get("type").and_then(Value::as_str) != Some("rec") {
        return None;
    }
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default();
    Some(match s("action") {
        "days" => Ok(Cmd::Days),
        "day" => proto::parse_date(s("date")).map(Cmd::Day).ok_or_else(|| "日付は YYYY-MM-DD".to_string()),
        "play" => proto::parse_time(s("from")).map(Cmd::Play).ok_or_else(|| "時刻は YYYY-MM-DDTHH:MM[:SS]".to_string()),
        "live" => Ok(Cmd::Live),
        "download" => match (proto::parse_time(s("from")), proto::parse_time(s("to"))) {
            (Some(f), Some(t)) if t > f && proto::to_secs(t) - proto::to_secs(f) <= MAX_DOWNLOAD_SECS => Ok(Cmd::Download(f, t)),
            (Some(f), Some(t)) if t > f => Err(format!("取り出せるのは 1 回 {} 時間までです", MAX_DOWNLOAD_SECS / 3600)),
            (Some(_), Some(_)) => Err("終わりは始まりより後にしてください".into()),
            _ => Err("時刻は YYYY-MM-DDTHH:MM[:SS]".into()),
        },
        "download_cancel" => Ok(Cmd::DownloadCancel),
        other => Err(format!("知らない action: {other}")),
    })
}

/// 取り出し 1 本 (MP4 を作る → 見る側へ流す)
struct Dl {
    stop: Arc<AtomicBool>,
    rx: Receiver<DlEv>,
    tmp: PathBuf,
    /// 流している途中 (作り終えた後)
    sending: Option<Sending>,
}

struct Sending {
    file: File,
    /// まだ受け取られていない 1 通 (テキストかバイナリ)。None なら次を読む
    pending: Option<(bool, Vec<u8>)>,
    /// 流し始めの見出しを送った
    header: Option<String>,
    done: bool,
}

impl Drop for Dl {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.sending = None;
        let _ = fs::remove_file(&self.tmp);
    }
}

enum DlEv {
    Progress(fetch::Progress),
    Ready(DlInfo, u64),
    Failed(String),
}

pub struct Rec {
    backend: Arc<dyn Backend>,
    /// caps を一度出した (SD は分かった時に [`RecOut::Caps`] で全員へ出す)
    caps_sent: bool,
    plays: HashMap<String, Play>,
    downloads: HashMap<String, Dl>,
    /// 一覧の答え (別スレッド) → main
    tx: Sender<RecOut>,
    rx: Receiver<RecOut>,
}

impl Rec {
    /// このカメラが NVR のチャンネル (RTSP の path が `trackID=N`) なら IDIS、それ以外で資格情報があれば SD
    /// (TS-NS320W 系。SD の一覧が読めたら caps を出す)。資格情報が無ければ None
    /// `name` は録画の画面のカメラ名 (SD のいちばん上のフォルダを選ぶ手がかり。空でもよい)
    pub fn new(rtsp_url: &str, name: &str) -> Option<Rec> {
        let backend: Arc<dyn Backend> = match target(rtsp_url) {
            Some((config, cam)) => Arc::new(Idis { config, cam }),
            None => Arc::new(crate::rec_sd::Sd::new(rtsp_url, name)?.into_backend()),
        };
        Some(Self::with_backend(backend))
    }

    pub(crate) fn with_backend(backend: Arc<dyn Backend>) -> Rec {
        let (tx, rx) = mpsc::channel();
        Rec { backend, caps_sent: false, plays: HashMap::new(), downloads: HashMap::new(), tx, rx }
    }

    /// データチャネルが開いたとき・`hello` で送る。見る側はこれを見て「録画を見る」を出す (まだ分からなければ None)
    pub fn caps(&self) -> Option<String> {
        let mut v = self.backend.caps()?;
        v["type"] = json!("rec");
        v["event"] = json!("caps");
        Some(v.to_string())
    }

    /// `type: "rec"` なら受けて Some (中身は Some(true) = その人の映像を録画に切り替える / Some(false) = ライブに戻す)。
    /// 答えは [`Rec::poll`] から
    pub fn on_text(&mut self, viewer_id: &str, text: &str) -> Option<Option<bool>> {
        let cmd = match parse(text)? {
            Ok(c) => c,
            Err(message) => {
                self.reply(viewer_id, json!({ "type": "rec", "event": "error", "message": message }));
                return Some(None);
            }
        };
        Some(match cmd {
            Cmd::Days | Cmd::Day(_) => {
                self.list(viewer_id, cmd);
                None
            }
            Cmd::Play(from) => {
                self.plays.insert(viewer_id.to_string(), start_play(self.backend.clone(), from));
                let from = proto::fmt_time(from);
                self.reply(viewer_id, json!({ "type": "rec", "event": "state", "state": "playing", "from": from }));
                Some(true)
            }
            Cmd::Live => {
                self.plays.remove(viewer_id);
                self.reply(viewer_id, json!({ "type": "rec", "event": "state", "state": "live" }));
                Some(false)
            }
            Cmd::Download(from, to) => {
                let n = DL_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp = std::env::temp_dir().join(format!("alc-cam-rec-{}-{n}.mp4.part", std::process::id()));
                let dl = start_download(self.backend.clone(), from, to, tmp);
                // 前の取り出しは止める (一時ファイルも消える)
                self.downloads.insert(viewer_id.to_string(), dl);
                let (from, to) = (proto::fmt_time(from), proto::fmt_time(to));
                self.reply(viewer_id, json!({ "type": "rec", "event": "dl", "state": "fetching", "from": from, "to": to, "frames": 0, "bytes": 0 }));
                None
            }
            Cmd::DownloadCancel => {
                if self.downloads.remove(viewer_id).is_some() {
                    self.reply(viewer_id, json!({ "type": "rec", "event": "dl", "state": "error", "message": fetch::CANCELLED }));
                }
                None
            }
        })
    }

    /// 繋がっていない人の再生は始めない (`Hub::set_rec` が false のとき)
    pub fn refuse(&mut self, viewer_id: &str) {
        self.plays.remove(viewer_id);
        let message = "まだ映像が繋がっていません";
        self.reply(viewer_id, json!({ "type": "rec", "event": "state", "state": "live", "message": message }));
    }

    /// 居なくなった見る人の再生・取り出しを止める
    pub fn retain(&mut self, alive: impl Fn(&str) -> bool) {
        self.plays.retain(|id, _| alive(id));
        self.downloads.retain(|id, _| alive(id));
    }

    /// MP4 を流している見る人
    pub fn sending(&self) -> Vec<String> {
        self.downloads.iter().filter(|(_, d)| d.sending.is_some()).map(|(id, _)| id.clone()).collect()
    }

    /// 見る人 `viewer_id` へ取り出した MP4 の続きを流す。`send(binary, bytes)` が false (SCTP に空きが無い) なら
    /// その 1 通を持ち越して次の巡に送り直す。見出し (テキスト) → 中身 (バイナリ) → 終わり (テキスト) の順
    pub fn pump(&mut self, viewer_id: &str, send: &mut dyn FnMut(bool, &[u8]) -> bool) {
        let Some(s) = self.downloads.get_mut(viewer_id).and_then(|d| d.sending.as_mut()) else { return };
        let mut sent = 0;
        while sent < PUMP_PER_STEP {
            if s.pending.is_none() {
                s.pending = if let Some(h) = s.header.take() {
                    Some((false, h.into_bytes()))
                } else {
                    let mut buf = vec![0u8; CHUNK];
                    match s.file.read(&mut buf) {
                        Ok(0) => {
                            s.done = true;
                            Some((false, json!({ "type": "rec", "event": "dl", "state": "done" }).to_string().into_bytes()))
                        }
                        Ok(n) => {
                            buf.truncate(n);
                            Some((true, buf))
                        }
                        Err(e) => {
                            s.done = true;
                            let message = format!("読めません: {e}");
                            Some((false, json!({ "type": "rec", "event": "dl", "state": "error", "message": message }).to_string().into_bytes()))
                        }
                    }
                };
            }
            let Some((binary, data)) = &s.pending else { break };
            if !send(*binary, data) {
                return;
            }
            sent += data.len();
            s.pending = None;
            if s.done {
                self.downloads.remove(viewer_id);
                return;
            }
        }
    }

    pub fn poll(&mut self) -> Vec<RecOut> {
        let mut out: Vec<RecOut> = self.rx.try_iter().collect();
        if !self.caps_sent {
            if let Some(text) = self.caps() {
                self.caps_sent = true;
                out.push(RecOut::Caps { text });
            }
        }
        let mut ended = Vec::new();
        for (id, p) in &self.plays {
            loop {
                match p.rx.try_recv() {
                    Ok(Ev::Frame(frame)) => out.push(RecOut::Frame { viewer_id: id.clone(), frame }),
                    Ok(Ev::Pos(time)) => out.push(text(id, json!({ "type": "rec", "event": "pos", "time": time }))),
                    Ok(Ev::Note(message)) => out.push(text(id, json!({ "type": "rec", "event": "note", "message": message }))),
                    Ok(Ev::End(message)) => {
                        out.push(text(id, json!({ "type": "rec", "event": "state", "state": "live", "message": message })));
                        ended.push(id.clone());
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        ended.push(id.clone());
                        break;
                    }
                }
            }
        }
        for id in ended {
            self.plays.remove(&id);
            out.push(RecOut::Live { viewer_id: id });
        }
        let mut failed = Vec::new();
        for (id, d) in &mut self.downloads {
            while let Ok(ev) = d.rx.try_recv() {
                match ev {
                    DlEv::Progress(p) => {
                        let (time, frames, bytes) = (proto::fmt_time(p.time), p.frames, p.bytes);
                        out.push(text(id, json!({ "type": "rec", "event": "dl", "state": "fetching", "time": time, "frames": frames, "bytes": bytes })));
                    }
                    DlEv::Ready(sum, size) => match File::open(&d.tmp) {
                        Ok(file) => {
                            let header = json!({
                                "type": "rec", "event": "dl", "state": "sending", "name": sum.name, "size": size,
                                "first": proto::fmt_time(sum.first), "last": proto::fmt_time(sum.last), "frames": sum.frames, "gaps": sum.gaps,
                            });
                            d.sending = Some(Sending { file, pending: None, header: Some(header.to_string()), done: false });
                        }
                        Err(e) => {
                            out.push(text(id, json!({ "type": "rec", "event": "dl", "state": "error", "message": format!("読めません: {e}") })));
                            failed.push(id.clone());
                        }
                    },
                    DlEv::Failed(message) => {
                        out.push(text(id, json!({ "type": "rec", "event": "dl", "state": "error", "message": message })));
                        failed.push(id.clone());
                    }
                }
            }
        }
        for id in failed {
            self.downloads.remove(&id);
        }
        out
    }

    fn reply(&self, viewer_id: &str, v: Value) {
        let _ = self.tx.send(text(viewer_id, v));
    }

    /// 一覧は録画機に繋いで読むので別スレッドで (映像を止めない)
    fn list(&self, viewer_id: &str, cmd: Cmd) {
        let (backend, tx, id) = (self.backend.clone(), self.tx.clone(), viewer_id.to_string());
        thread::spawn(move || {
            let res = match cmd {
                Cmd::Days => backend.days().map(|days| json!({ "type": "rec", "event": "days", "days": days })),
                Cmd::Day(day) => backend.hours(day).map(|hours| json!({ "type": "rec", "event": "day", "date": date(day), "hours": hours })),
                _ => unreachable!("一覧だけ"),
            };
            let v = res.unwrap_or_else(|message| json!({ "type": "rec", "event": "error", "message": message }));
            let _ = tx.send(text(&id, v));
        });
    }
}

fn text(viewer_id: &str, v: Value) -> RecOut {
    RecOut::Text { viewer_id: viewer_id.to_string(), text: v.to_string() }
}

fn date(v: u32) -> String {
    proto::fmt_time(v)[..10].to_string()
}

/// `20261211-080000`
fn compact(v: u32) -> String {
    proto::fmt_time(v).replace(['-', ':'], "").replace(' ', "-")
}

/// 取り出しのスレッド: 録画機から MP4 を一時ファイルに作る
fn start_download(backend: Arc<dyn Backend>, from: u32, to: u32, tmp: PathBuf) -> Dl {
    let (tx, rx) = mpsc::channel::<DlEv>();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let path = tmp.clone();
    thread::spawn(move || {
        let res = (|| {
            let info = backend.download(from, to, &path, &mut |p| {
                let _ = tx.send(DlEv::Progress(p.clone()));
                !flag.load(Ordering::Relaxed)
            })?;
            let size = fs::metadata(&path).map_err(|e| e.to_string())?.len();
            Ok::<_, String>((info, size))
        })();
        if flag.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&path);
            return;
        }
        let _ = tx.send(match res {
            Ok((sum, size)) => DlEv::Ready(sum, size),
            Err(e) => DlEv::Failed(e),
        });
    });
    Dl { stop, rx, tmp, sending: None }
}

/// 再生のスレッド: 録画機から読み、等倍で送る。止められる・見る側が居なくなったら閉じる
fn start_play(backend: Arc<dyn Backend>, from: u32) -> Play {
    // main が遅れたら録画機を読むのを待つ (溜め込まない)
    let (tx, rx) = mpsc::sync_channel::<Ev>(64);
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    thread::spawn(move || {
        let mut out = Pacer { tx: &tx, stop: &flag, t0: Instant::now(), out_ms: 0, last_pos: None, started: false };
        let res = backend.play(from, &mut out);
        if !flag.load(Ordering::Relaxed) {
            let _ = tx.send(Ev::End(res.err().unwrap_or_else(|| "録画の終わりまで再生しました".into())));
        }
    });
    Play { rx, stop }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvr_channel_from_rtsp() {
        let (c, cam) = target("rtsp://admin:p%40ss@192.0.2.10:554/trackID=3").unwrap();
        assert_eq!((c.nvr.as_str(), c.user.as_str(), cam), ("192.0.2.10:8016", "admin", 2));
        assert_eq!(c.password_sha256, session::password_hash("p@ss"));
        assert!(target("rtsp://u:p@192.0.2.20:554/stream2").is_none(), "NVR のチャンネルでない");
        assert!(target("rtsp://u@192.0.2.10:554/trackID=1").is_none(), "パスワードなし");
        assert!(target("rtsp://u:p@192.0.2.10:554/trackID=9").is_none(), "CH9 は無い");
        assert_eq!(track_id("rtsp://h/Streaming/TrackID=12?x"), Some(12));
    }

    #[test]
    fn parses_rec_commands() {
        assert_eq!(parse(r#"{"type":"rec","action":"days"}"#), Some(Ok(Cmd::Days)));
        assert_eq!(parse(r#"{"type":"rec","action":"day","date":"2026-12-10"}"#), Some(Ok(Cmd::Day(proto::pack_time(2026, 12, 10, 0, 0, 0)))));
        assert_eq!(parse(r#"{"type":"rec","action":"play","from":"2026-12-10T12:30"}"#), Some(Ok(Cmd::Play(proto::pack_time(2026, 12, 10, 12, 30, 0)))));
        assert_eq!(parse(r#"{"type":"rec","action":"live"}"#), Some(Ok(Cmd::Live)));
        assert!(matches!(parse(r#"{"type":"rec","action":"play","from":"x"}"#), Some(Err(_))));
        assert!(matches!(parse(r#"{"type":"rec","action":"nope"}"#), Some(Err(_))));
        let f = proto::pack_time(2026, 12, 10, 12, 0, 0);
        assert_eq!(
            parse(r#"{"type":"rec","action":"download","from":"2026-12-10T12:00","to":"2026-12-10T12:05"}"#),
            Some(Ok(Cmd::Download(f, proto::add_secs(f, 300))))
        );
        assert!(matches!(parse(r#"{"type":"rec","action":"download","from":"2026-12-10T12:00","to":"2026-12-10T15:00"}"#), Some(Err(e)) if e.contains("2 時間")));
        assert!(matches!(parse(r#"{"type":"rec","action":"download","from":"2026-12-10T12:00","to":"2026-12-10T11:00"}"#), Some(Err(_))));
        assert!(matches!(parse(r#"{"type":"rec","action":"download","from":"x","to":"y"}"#), Some(Err(_))));
        assert_eq!(parse(r#"{"type":"rec","action":"download_cancel"}"#), Some(Ok(Cmd::DownloadCancel)));
        assert_eq!(parse(r#"{"type":"ptz","action":"days"}"#), None);
        assert_eq!(parse("x"), None);
    }

    #[test]
    fn caps_and_live_reply() {
        let mut r = Rec::new("rtsp://admin:pw@192.0.2.10:554/trackID=2", "").unwrap();
        assert_eq!(serde_json::from_str::<Value>(&r.caps().unwrap()).unwrap(), json!({"channel":2,"type":"rec","event":"caps"}));
        assert_eq!(r.on_text("v1", r#"{"type":"hello"}"#), None);
        assert_eq!(r.on_text("v1", r#"{"type":"rec","action":"live"}"#), Some(Some(false)));
        assert_eq!(r.on_text("v1", r#"{"type":"rec","action":"zzz"}"#), Some(None));
        let out: Vec<RecOut> = r.poll().into_iter().filter(|o| !matches!(o, RecOut::Caps { .. })).collect();
        let texts: Vec<Value> = out
            .iter()
            .map(|o| match o {
                RecOut::Text { viewer_id, text } if viewer_id == "v1" => serde_json::from_str(text).unwrap(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(texts[0], json!({"type":"rec","event":"state","state":"live"}));
        assert_eq!(texts[1]["event"], "error");
    }

    /// 偽の NVR (パスワード secret) を TCP で立てる
    fn fake_nvr() -> u16 {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                thread::spawn(move || {
                    let mut nvr = crate::fake_nvr::FakeNvr::new(&session::password_hash("secret"));
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = s.read(&mut buf) {
                        if n == 0 || nvr.write_all(&buf[..n]).is_err() {
                            return;
                        }
                        let out: Vec<u8> = nvr.out.drain(..).collect();
                        if s.write_all(&out).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    pub(crate) fn wait_for(r: &mut Rec, until: impl Fn(&[RecOut]) -> bool) -> Vec<RecOut> {
        let mut all = Vec::new();
        let t0 = Instant::now();
        while !until(&all) {
            assert!(t0.elapsed() < Duration::from_secs(20), "来ない: {all:?}");
            all.extend(r.poll().into_iter().filter(|o| !matches!(o, RecOut::Caps { .. })));
            thread::sleep(Duration::from_millis(20));
        }
        all
    }

    #[test]
    fn lists_and_plays_from_the_nvr() {
        let mut r = Rec::new("rtsp://admin:secret@127.0.0.1:554/trackID=1", "").unwrap();
        r.backend = Arc::new(Idis { config: Config { nvr: format!("127.0.0.1:{}", fake_nvr()), ..target("rtsp://admin:secret@127.0.0.1:554/trackID=1").unwrap().0 }, cam: 0 });

        assert_eq!(r.on_text("v1", r#"{"type":"rec","action":"days"}"#), Some(None));
        assert_eq!(r.on_text("v1", r#"{"type":"rec","action":"day","date":"2026-12-10"}"#), Some(None));
        let got = wait_for(&mut r, |o| o.len() >= 2);
        let texts: Vec<Value> = got.iter().map(|o| match o {
            RecOut::Text { text, .. } => serde_json::from_str(text).unwrap(),
            other => panic!("{other:?}"),
        }).collect();
        let days = texts.iter().find(|v| v["event"] == "days").unwrap();
        assert_eq!(days["days"], json!(["2026-12-10"]));
        let day = texts.iter().find(|v| v["event"] == "day").unwrap();
        let hours: Vec<usize> = (0..24).filter(|&h| day["hours"][h] == true).collect();
        assert_eq!(hours, [12, 14]);

        // 12:00:40 から: 5 枚 (1 秒ごと) → 13 時は飛ばして 14:00 の 3 枚 → 終わり。等倍なので数秒かかる
        assert_eq!(r.on_text("v1", r#"{"type":"rec","action":"play","from":"2026-12-10T12:00:40"}"#), Some(Some(true)));
        let got = wait_for(&mut r, |o| o.iter().any(|x| matches!(x, RecOut::Live { .. })));
        let frames: Vec<&Frame> = got.iter().filter_map(|o| match o { RecOut::Frame { frame, .. } => Some(frame), _ => None }).collect();
        assert_eq!(frames.len(), 8);
        assert!(frames[0].key);
        assert!(frames.windows(2).all(|w| w[1].ts > w[0].ts), "時刻は進むだけ");
        let texts: Vec<Value> = got.iter().filter_map(|o| match o { RecOut::Text { text, .. } => serde_json::from_str(text).ok(), _ => None }).collect();
        assert_eq!(texts[0], json!({"type":"rec","event":"state","state":"playing","from":"2026-12-10 12:00:40"}));
        // 途切れは 200ms に詰めて流す (位置は 1 秒ごとに間引くので 14:00 台のどれか)
        assert!(texts.iter().any(|v| v["event"] == "pos" && v["time"].as_str().is_some_and(|t| t.starts_with("2026-12-10 14:00"))), "{texts:?}");
        assert_eq!(texts.last().unwrap()["state"], "live");
    }

    #[test]
    fn downloads_mp4_over_the_channel_with_backpressure() {
        let mut r = Rec::new("rtsp://admin:secret@127.0.0.1:554/trackID=1", "").unwrap();
        r.backend = Arc::new(Idis { config: Config { nvr: format!("127.0.0.1:{}", fake_nvr()), ..target("rtsp://admin:secret@127.0.0.1:554/trackID=1").unwrap().0 }, cam: 0 });
        assert_eq!(r.on_text("v1", r#"{"type":"rec","action":"download","from":"2026-12-10T12:00","to":"2026-12-10T14:00"}"#), Some(None));
        // 作り終わるまで待つ (fetching の途中経過のあと sending に入る)
        let t0 = Instant::now();
        let mut texts: Vec<Value> = Vec::new();
        while r.sending().is_empty() {
            assert!(t0.elapsed() < Duration::from_secs(20), "{texts:?}");
            for o in r.poll() {
                if let RecOut::Text { text, .. } = o {
                    texts.push(serde_json::from_str(&text).unwrap());
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(texts[0]["state"], "fetching");
        assert_eq!(r.sending(), ["v1"]);

        // 1 通目は受け取られない (空きなし) → 持ち越して次の巡に同じものを送る
        let mut msgs: Vec<(bool, Vec<u8>)> = Vec::new();
        let mut refuse = true;
        r.pump("v1", &mut |b, d| {
            if refuse {
                refuse = false;
                return false;
            }
            msgs.push((b, d.to_vec()));
            true
        });
        assert!(msgs.is_empty());
        while !r.sending().is_empty() {
            r.pump("v1", &mut |b, d| {
                msgs.push((b, d.to_vec()));
                true
            });
        }
        let header: Value = serde_json::from_slice(&msgs[0].1).unwrap();
        assert!(!msgs[0].0);
        assert_eq!(header["state"], "sending");
        // 2 時間ちょうどまで頼める。13 時は飛ばし、14:00:00 の 1 枚まで
        assert_eq!(header["name"], "CH1_20261210-120000_20261210-140000.mp4");
        assert_eq!(header["frames"], 16);
        let body: Vec<u8> = msgs[1..msgs.len() - 1].iter().inspect(|(b, _)| assert!(*b)).flat_map(|(_, d)| d.clone()).collect();
        assert_eq!(body.len() as u64, header["size"].as_u64().unwrap());
        assert_eq!(&body[4..8], b"ftyp");
        let last: Value = serde_json::from_slice(&msgs.last().unwrap().1).unwrap();
        assert_eq!(last["state"], "done");
        assert!(r.downloads.is_empty(), "流し終えたら一時ファイルごと畳む");
    }

    #[test]
    fn cancel_and_leaving_remove_the_download() {
        let mut r = Rec::new("rtsp://admin:secret@127.0.0.1:554/trackID=1", "").unwrap();
        r.backend = Arc::new(Idis { config: Config { nvr: format!("127.0.0.1:{}", fake_nvr()), ..target("rtsp://admin:secret@127.0.0.1:554/trackID=1").unwrap().0 }, cam: 0 });
        r.on_text("v1", r#"{"type":"rec","action":"download","from":"2026-12-10T12:00","to":"2026-12-10T12:01"}"#);
        let tmp = r.downloads["v1"].tmp.clone();
        r.on_text("v1", r#"{"type":"rec","action":"download_cancel"}"#);
        assert!(r.downloads.is_empty());
        let texts: Vec<Value> = r.poll().into_iter().filter_map(|o| match o { RecOut::Text { text, .. } => serde_json::from_str(&text).ok(), _ => None }).collect();
        assert_eq!(texts.last().unwrap()["message"], fetch::CANCELLED);
        thread::sleep(Duration::from_millis(300));
        assert!(!tmp.exists(), "一時ファイルは残さない");

        r.on_text("v2", r#"{"type":"rec","action":"download","from":"2026-12-10T12:00","to":"2026-12-10T12:01"}"#);
        r.retain(|id| id != "v2");
        assert!(r.downloads.is_empty());
        // 取り出していない人の取り消しは何も返さない
        r.on_text("v3", r#"{"type":"rec","action":"download_cancel"}"#);
        assert!(r.poll().iter().all(|o| !matches!(o, RecOut::Text { viewer_id, .. } if viewer_id == "v3")));
    }

    #[test]
    fn plays_the_sd_across_files_and_gaps() {
        let mut r = Rec::with_backend(Arc::new(crate::rec_sd::tests::sd_for(crate::rec_sd::tests::fake_sd_camera()).into_backend()));
        let caps: Vec<RecOut> = r.poll();
        assert!(matches!(&caps[..], [RecOut::Caps { text }] if text.contains("\"source\":\"sd\"")));
        // 08:00:01 から: 1 本目の直前のキー (08:00:01) → 2 本目 → 9 時は飛ばして 10:00 → 終わり。等倍なので数秒
        assert_eq!(r.on_text("v1", r#"{"type":"rec","action":"play","from":"2026-12-11T08:00:01"}"#), Some(Some(true)));
        let got = wait_for(&mut r, |o| o.iter().any(|x| matches!(x, RecOut::Live { .. })));
        let frames: Vec<&Frame> = got.iter().filter_map(|o| match o { RecOut::Frame { frame, .. } => Some(frame), _ => None }).collect();
        assert_eq!(frames.len(), 5 + 10 + 10, "1 本目の残り 1 秒 + 2 本目 + 10 時の 1 本");
        assert!(frames[0].key && frames[0].data.starts_with(&[0, 0, 0, 1, 0x67]), "キーには SPS/PPS を付ける");
        assert!(frames.windows(2).all(|w| w[1].ts > w[0].ts));
        let texts: Vec<Value> = got.iter().filter_map(|o| match o { RecOut::Text { text, .. } => serde_json::from_str(text).ok(), _ => None }).collect();
        assert!(texts.iter().any(|v| v["event"] == "note"));
        assert!(texts.iter().any(|v| v["event"] == "pos" && v["time"].as_str().is_some_and(|t| t.starts_with("2026-12-11 10:00"))), "{texts:?}");
        assert_eq!(texts.last().unwrap()["state"], "live");
    }
}
