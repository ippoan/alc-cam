//! IDIS の NVR から録画を取り出す (0.5.8〜)。プロトコルは `cam_idis`、ここは設定・TCP・ファイル・スレッド。
//!
//! 接続先・ユーザー名・パスワードは、拡張が要求に付ける `nvr` (0.5.10〜。担当カメラのうち NVR のチャンネル (RTSP の path が
//! `trackID=N`) の host・ユーザー名・パスワード。DirectIP は RTSP と同じアカウント) を使い、無ければ host の設定ファイル
//! `idis.json` (exe の隣 = `%LOCALAPPDATA%\alc-cam\`。パスワードは SHA-256) を使う。拡張から来るのは「どのカメラのいつ」だけで、返すのは一覧・途中経過・保存したファイルのパス
//! (映像の中身は native messaging の 1 通 1MB の上限があるので送らない)。
//!
//! ```json
//! { "nvr": "<NVR の IP>:8016", "user": "admin", "password_sha256": "<大文字 16 進 64 桁>",
//!   "out_dir": "(省略時は %USERPROFILE%\\Videos\\IDIS)", "cameras": ["構内１", "国道側出入口", "..."] }
//! ```
//!
//! 作るのは `alc-cam-host idis-setup <NVR の IP[:8016]> [ユーザー名]` (パスワードは環境変数 IDIS_PASSWORD から読み、
//! SHA-256 にして書く。平文は残さない)。環境変数 IDIS_NVR / IDIS_USER / IDIS_PASSWORD があればファイルより優先する
//! (実機での試験用)。`idis-list` / `idis-list-day` / `idis-fetch` で拡張なしに同じ処理を試せる。
//!
//! 注意: ログインはパスワードの SHA-256 を平文で送る。8016 番を社内 LAN の外に出さない。

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::BufWriter;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use cam_idis::fetch::{self, MAX_CAMS};
use cam_idis::proto;
use cam_idis::session::{self, Session};
use serde::{Deserialize, Serialize};

use crate::native::{IdisDay, IdisNvr, Out};

const CONFIG_FILE: &str = "idis.json";
const DEFAULT_PORT: u16 = 8016;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 応答の待ち。録画の無いところのフレーム要求は返りが遅いことがある
const READ_TIMEOUT: Duration = Duration::from_secs(15);

fn default_user() -> String {
    "admin".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    pub nvr: String,
    #[serde(default = "default_user")]
    pub user: String,
    pub password_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_dir: Option<String>,
    /// カメラ 0, 1, … の表示名 (無ければ CH1, CH2, …)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cameras: Vec<String>,
}

impl Config {
    /// `host` に既定の port を足す (IPv6 は `[..]:port` で書いてもらう)
    fn addr(&self) -> String {
        if self.nvr.contains(':') && !self.nvr.ends_with(']') {
            self.nvr.clone()
        } else {
            format!("{}:{DEFAULT_PORT}", self.nvr)
        }
    }

    pub fn camera_labels(&self) -> Vec<String> {
        (0..MAX_CAMS)
            .map(|i| match self.cameras.get(i).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                Some(name) => format!("CH{} {name}", i + 1),
                None => format!("CH{}", i + 1),
            })
            .collect()
    }

    fn out_dir(&self) -> PathBuf {
        if let Some(d) = self.out_dir.as_deref().filter(|d| !d.trim().is_empty()) {
            return PathBuf::from(d);
        }
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_else(|| ".".into());
        PathBuf::from(home).join("Videos").join("IDIS")
    }
}

fn config_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("host の場所が分かりません: {e}"))?;
    Ok(exe.with_file_name(CONFIG_FILE))
}

/// 拡張が渡した接続先 (あれば) を設定に重ねる。出力先は idis.json のものを使う。
/// `names` (担当カメラの名前) があれば表示名はそれ
fn resolve(nvr: Option<IdisNvr>, names: Vec<String>) -> Result<Config, String> {
    let mut c = match nvr {
        Some(n) => {
            if n.host.trim().is_empty() || n.password.is_empty() {
                return Err("録画機の接続先かパスワードがありません (担当カメラの設定を確かめてください)".into());
            }
            let file = load_config().ok();
            Config {
                nvr: match n.port {
                    Some(p) => format!("{}:{p}", n.host.trim()),
                    None if n.host.contains(':') && !n.host.starts_with('[') => format!("[{}]", n.host.trim()),
                    None => n.host.trim().to_string(),
                },
                user: if n.user.is_empty() { default_user() } else { n.user },
                password_sha256: session::password_hash(&n.password),
                out_dir: file.as_ref().and_then(|f| f.out_dir.clone()),
                cameras: file.map(|f| f.cameras).unwrap_or_default(),
            }
        }
        None => load_config().map_err(|e| {
            format!("この PC の担当カメラに録画機 (IDIS) のチャンネルがありません。{e}")
        })?,
    };
    if names.iter().any(|n| !n.trim().is_empty()) {
        c.cameras = names;
    }
    Ok(c)
}

/// 設定ファイル + 環境変数 (IDIS_NVR / IDIS_USER / IDIS_PASSWORD が優先)
pub fn load_config() -> Result<Config, String> {
    let path = config_path()?;
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let file: Option<Config> = match fs::read_to_string(&path) {
        Ok(s) => Some(serde_json::from_str(&s).map_err(|e| format!("{} が読めません: {e}", path.display()))?),
        Err(_) => None,
    };
    let mut c = match (file, env("IDIS_NVR")) {
        (Some(c), _) => c,
        (None, Some(nvr)) => Config { nvr, user: default_user(), password_sha256: String::new(), out_dir: None, cameras: Vec::new() },
        (None, None) => {
            return Err(format!(
                "IDIS の設定がありません ({} を `alc-cam-host idis-setup <NVR の IP>` で作ってください)",
                path.display()
            ))
        }
    };
    if let Some(nvr) = env("IDIS_NVR") {
        c.nvr = nvr;
    }
    if let Some(user) = env("IDIS_USER") {
        c.user = user;
    }
    if let Some(p) = env("IDIS_PASSWORD") {
        c.password_sha256 = session::password_hash(&p);
    }
    if !session::is_hash(&c.password_sha256) {
        return Err("IDIS のパスワードがありません (password_sha256 は 16 進 64 桁。環境変数 IDIS_PASSWORD でも可)".into());
    }
    Ok(c)
}

/// 繋いでログインまで
pub(crate) fn connect(c: &Config) -> Result<Session<TcpStream>, String> {
    let addr = c.addr();
    let sa = addr
        .to_socket_addrs()
        .map_err(|e| format!("NVR の宛先が読めません: {e}"))?
        .next()
        .ok_or("NVR の宛先が読めません")?;
    let s = TcpStream::connect_timeout(&sa, CONNECT_TIMEOUT).map_err(|e| format!("NVR に繋がりません: {e}"))?;
    s.set_read_timeout(Some(READ_TIMEOUT)).map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(READ_TIMEOUT)).map_err(|e| e.to_string())?;
    s.set_nodelay(true).map_err(|e| e.to_string())?;
    let mut sess = Session::open(s, false).map_err(|e| format!("NVR のハンドシェイクに失敗: {e}"))?;
    sess.login_ok(&c.user, &c.password_sha256).map_err(|e| e.to_string())?;
    Ok(sess)
}

fn date_str(v: u32) -> String {
    proto::fmt_time(v)[..10].to_string()
}

/// 保存するファイル名: `CH1_20261210-120000_120500.mp4` (日をまたげば終わりも日付つき)
fn file_name(cam: u32, from: u32, to: u32) -> String {
    let compact = |v: u32| proto::fmt_time(v).replace(['-', ':'], "").replace(' ', "-");
    let (f, t) = (compact(from), compact(to));
    let t = if f[..8] == t[..8] { t[9..].to_string() } else { t };
    format!("CH{}_{f}_{t}.mp4", cam + 1)
}

/// 同じ名前があれば `_2`, `_3`, … を付ける
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let stem = name.trim_end_matches(".mp4");
    (2..).map(|i| dir.join(format!("{stem}_{i}.mp4"))).find(|p| !p.exists()).unwrap_or(p)
}

pub enum Job {
    List { id: String },
    ListDay { id: String, date: String },
    Fetch { id: String, cam: u32, from: String, to: String },
}

impl Job {
    fn id(&self) -> &str {
        match self {
            Job::List { id } | Job::ListDay { id, .. } | Job::Fetch { id, .. } => id,
        }
    }
}

/// 1 本のスレッドで 1 件ずつ (NVR への接続は同時に 1 本)。結果は `rx` へ
pub struct Idis {
    tx: Sender<(Job, Option<IdisNvr>, Vec<String>)>,
    pub rx: Receiver<Out>,
    cancelled: Arc<Mutex<HashSet<String>>>,
    /// 受けたがまだ終わっていない件数
    pending: Arc<AtomicUsize>,
}

impl Idis {
    pub fn start() -> Idis {
        let (tx, jobs) = mpsc::channel::<(Job, Option<IdisNvr>, Vec<String>)>();
        let (out_tx, rx) = mpsc::channel::<Out>();
        let cancelled = Arc::new(Mutex::new(HashSet::new()));
        let pending = Arc::new(AtomicUsize::new(0));
        let (c2, p2) = (cancelled.clone(), pending.clone());
        thread::spawn(move || {
            for (job, nvr, names) in jobs {
                let id = job.id().to_string();
                let is_cancelled = || c2.lock().map(|s| s.contains(&id)).unwrap_or(false);
                let emit = |m: Out| {
                    let _ = out_tx.send(m);
                };
                let res = if is_cancelled() {
                    Err(fetch::CANCELLED.to_string())
                } else {
                    resolve(nvr, names).and_then(|c| run(&c, job, &emit, &is_cancelled))
                };
                if let Err(message) = res {
                    emit(Out::IdisError { id: id.clone(), message });
                }
                if let Ok(mut s) = c2.lock() {
                    s.remove(&id);
                }
                p2.fetch_sub(1, Ordering::Relaxed);
            }
        });
        Idis { tx, rx, cancelled, pending }
    }

    pub fn send(&self, job: Job, nvr: Option<IdisNvr>, names: Vec<String>) {
        self.pending.fetch_add(1, Ordering::Relaxed);
        if self.tx.send((job, nvr, names)).is_err() {
            self.pending.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// 走っている・待っている件を止める (知らない id は何もしない: 終わった件の印を残さない)
    pub fn cancel(&self, id: &str) {
        if self.is_busy() {
            if let Ok(mut s) = self.cancelled.lock() {
                s.insert(id.to_string());
            }
        }
    }

    pub fn is_busy(&self) -> bool {
        self.pending.load(Ordering::Relaxed) > 0
    }
}

/// 1 件を通す。`emit` は途中経過と結果、Err は `idis_error` になる
fn run(c: &Config, job: Job, emit: &dyn Fn(Out), cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    match job {
        Job::List { id } => {
            let mut s = connect(c)?;
            let days = fetch::list_days(&mut s)?;
            let days = days.into_iter().map(|d| IdisDay { date: date_str(d.day), cams: d.cams }).collect();
            emit(Out::IdisDays { id, cameras: c.camera_labels(), days });
        }
        Job::ListDay { id, date } => {
            let day = proto::parse_date(&date).ok_or("日付は YYYY-MM-DD で指定してください")?;
            let mut s = connect(c)?;
            let hours = fetch::list_day(&mut s, day)?.unwrap_or_default();
            emit(Out::IdisHours { id, date: date_str(day), cameras: c.camera_labels(), hours });
        }
        Job::Fetch { id, cam, from, to } => {
            let f = proto::parse_time(&from).ok_or("開始は YYYY-MM-DD HH:MM:SS で指定してください")?;
            let t = proto::parse_time(&to).ok_or("終了は YYYY-MM-DD HH:MM:SS で指定してください")?;
            let (path, sum) = fetch_to_file(c, cam, f, t, &mut |p| {
                emit(Out::IdisProgress { id: id.clone(), time: proto::fmt_time(p.time), frames: p.frames, bytes: p.bytes });
                !cancelled()
            })?;
            emit(Out::IdisDone {
                id,
                path: path.display().to_string(),
                name: sum.name.unwrap_or_default(),
                width: sum.size.0,
                height: sum.size.1,
                first: proto::fmt_time(sum.first),
                last: proto::fmt_time(sum.last),
                frames: sum.frames,
                gaps: sum.gaps,
                bytes: sum.bytes,
            });
        }
    }
    Ok(())
}

/// 書きかけは `.mp4.part` に置き、終わったら `.mp4` に rename する (失敗・取り消しでは消す)
fn fetch_to_file(
    c: &Config,
    cam: u32,
    from: u32,
    to: u32,
    on_progress: &mut dyn FnMut(&fetch::Progress) -> bool,
) -> Result<(PathBuf, fetch::Summary), String> {
    if to <= from {
        return Err("終了は開始より後にしてください".into());
    }
    if cam as usize >= MAX_CAMS {
        return Err(format!("カメラは CH1〜CH{MAX_CAMS} です"));
    }
    let dir = c.out_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("{} を作れません: {e}", dir.display()))?;
    let path = unique_path(&dir, &file_name(cam, from, to));
    let part = path.with_extension("mp4.part");
    let mut s = connect(c)?;
    let file = File::create(&part).map_err(|e| format!("{} を作れません: {e}", part.display()))?;
    match fetch::fetch(&mut s, cam, from, to, BufWriter::new(file), on_progress) {
        Ok((sum, w)) => {
            drop(w);
            fs::rename(&part, &path).map_err(|e| format!("{} に置けません: {e}", path.display()))?;
            Ok((path, sum))
        }
        Err(e) => {
            let _ = fs::remove_file(&part);
            Err(e)
        }
    }
}

// ---- コマンドライン (拡張なしでの設定と試験) ------------------------------------

const USAGE: &str = "\
alc-cam-host idis-setup <NVR の IP[:8016]> [ユーザー名]   設定 (idis.json) を書く。パスワードは環境変数 IDIS_PASSWORD
alc-cam-host idis-list                                    録画のある日
alc-cam-host idis-list-day YYYY-MM-DD                     その日の時間ごと・カメラごとの録画
alc-cam-host idis-fetch <CH 1〜8> \"YYYY-MM-DD HH:MM:SS\" \"YYYY-MM-DD HH:MM:SS\"   MP4 に取り出す";

/// `idis-*` のコマンドなら実行して終了コードを返す。それ以外 (Chrome からの起動。引数は拡張の origin) は None
pub fn cli(args: &[String]) -> Option<i32> {
    let cmd = args.get(1)?.as_str();
    if !cmd.starts_with("idis-") {
        return None;
    }
    let rest = &args[2..];
    let res = match (cmd, rest) {
        ("idis-setup", [nvr]) => setup(nvr, &default_user()),
        ("idis-setup", [nvr, user]) => setup(nvr, user),
        ("idis-list", []) => load_config().and_then(|c| {
            let mut s = connect(&c)?;
            let labels = c.camera_labels();
            for d in fetch::list_days(&mut s)? {
                let cams: Vec<&str> = d.cams.iter().map(|&i| labels[i as usize].as_str()).collect();
                println!("{}  {}", date_str(d.day), cams.join(", "));
            }
            Ok(())
        }),
        ("idis-list-day", [date]) => load_config().and_then(|c| {
            let day = proto::parse_date(date).ok_or("日付は YYYY-MM-DD")?;
            let mut s = connect(&c)?;
            let Some(hours) = fetch::list_day(&mut s, day)? else {
                println!("{date} は録画がありません");
                return Ok(());
            };
            println!("      CH1〜CH{MAX_CAMS}");
            for (h, cams) in hours.iter().enumerate() {
                let marks: String = (0..MAX_CAMS as u32).map(|i| if cams.contains(&i) { '■' } else { '・' }).collect();
                println!("{h:02}時  {marks}");
            }
            Ok(())
        }),
        ("idis-fetch", [ch, from, to]) => load_config().and_then(|c| {
            let ch: u32 = ch.parse().ok().filter(|n| (1..=MAX_CAMS as u32).contains(n)).ok_or("CH は 1〜8")?;
            let f = proto::parse_time(from).ok_or("開始は YYYY-MM-DD HH:MM:SS")?;
            let t = proto::parse_time(to).ok_or("終了は YYYY-MM-DD HH:MM:SS")?;
            let (path, sum) = fetch_to_file(&c, ch - 1, f, t, &mut |p| {
                eprint!("\r  {}  {} フレーム  {:.1} MB   ", proto::fmt_time(p.time), p.frames, p.bytes as f64 / 1e6);
                true
            })?;
            eprintln!();
            println!(
                "{} ({}x{})  {} 〜 {}  {} フレーム (途切れ {})  {:.1} MB -> {}",
                sum.name.unwrap_or_default(),
                sum.size.0,
                sum.size.1,
                proto::fmt_time(sum.first),
                proto::fmt_time(sum.last),
                sum.frames,
                sum.gaps,
                sum.bytes as f64 / 1e6,
                path.display()
            );
            Ok(())
        }),
        _ => Err(USAGE.to_string()),
    };
    Some(match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    })
}

/// 設定を書き (前の out_dir・cameras は残す)、ログインできるか確かめる
fn setup(nvr: &str, user: &str) -> Result<(), String> {
    let p = std::env::var("IDIS_PASSWORD").ok().filter(|p| !p.is_empty()).ok_or("環境変数 IDIS_PASSWORD にパスワードを入れてください")?;
    let path = config_path()?;
    let old: Option<Config> = fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok());
    let c = Config {
        nvr: nvr.to_string(),
        user: user.to_string(),
        password_sha256: session::password_hash(&p),
        out_dir: old.as_ref().and_then(|o| o.out_dir.clone()),
        cameras: old.map(|o| o.cameras).unwrap_or_default(),
    };
    let json = serde_json::to_string_pretty(&c).map_err(|e| e.to_string())?;
    fs::write(&path, json + "\n").map_err(|e| format!("{} に書けません: {e}", path.display()))?;
    println!("書きました: {}", path.display());
    connect(&c)?;
    println!("ログインできました ({})", c.addr());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_files_by_channel_and_range() {
        let f = proto::pack_time(2026, 12, 10, 12, 0, 0);
        assert_eq!(file_name(0, f, proto::pack_time(2026, 12, 10, 12, 5, 30)), "CH1_20261210-120000_120530.mp4");
        assert_eq!(file_name(4, f, proto::pack_time(2026, 12, 11, 1, 0, 0)), "CH5_20261210-120000_20261211-010000.mp4");
    }

    #[test]
    fn config_defaults_and_labels() {
        let c: Config = serde_json::from_str(r#"{"nvr":"nvr.local","password_sha256":"00","cameras":["構内１","",""]}"#).unwrap();
        assert_eq!(c.user, "admin");
        assert_eq!(c.addr(), "nvr.local:8016");
        let l = c.camera_labels();
        assert_eq!(l.len(), MAX_CAMS);
        assert_eq!(l[0], "CH1 構内１");
        assert_eq!(l[1], "CH2");
        let c = Config { nvr: "nvr.local:9000".into(), ..c };
        assert_eq!(c.addr(), "nvr.local:9000");
    }

    #[test]
    fn nvr_from_extension_overrides_file() {
        let n = IdisNvr { host: "192.0.2.10".into(), port: None, user: String::new(), password: "pw".into() };
        let c = resolve(Some(n), vec!["構内１".into(), String::new()]).unwrap();
        assert_eq!(c.addr(), "192.0.2.10:8016");
        assert_eq!(c.user, "admin");
        assert_eq!(c.password_sha256, session::password_hash("pw"));
        assert_eq!(c.camera_labels()[0], "CH1 構内１");
        assert_eq!(c.camera_labels()[1], "CH2");

        let n = IdisNvr { host: "nvr.local".into(), port: Some(9000), user: "op".into(), password: "pw".into() };
        let c = resolve(Some(n), vec![]).unwrap();
        assert_eq!((c.addr().as_str(), c.user.as_str()), ("nvr.local:9000", "op"));

        let n = IdisNvr { host: "fd00::1".into(), port: None, user: "op".into(), password: "pw".into() };
        assert_eq!(resolve(Some(n), vec![]).unwrap().addr(), "[fd00::1]:8016");

        let n = IdisNvr { host: "nvr.local".into(), port: None, user: "op".into(), password: String::new() };
        assert!(resolve(Some(n), vec![]).unwrap_err().contains("パスワード"));
    }

    #[test]
    fn unique_path_adds_suffix() {
        let dir = std::env::temp_dir().join(format!("alc-cam-idis-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(unique_path(&dir, "a.mp4"), dir.join("a.mp4"));
        fs::write(dir.join("a.mp4"), b"").unwrap();
        assert_eq!(unique_path(&dir, "a.mp4"), dir.join("a_2.mp4"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
