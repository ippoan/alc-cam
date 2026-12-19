//! host と拡張の自己更新。拡張が `update_check` を送った時だけ動く (配信中なら動いている host に、
//! そうでなければ (停止・待機・担当カメラなし) 拡張が確認のためだけに起動した host に)。
//!
//!   1. GitHub の最新 Release の `alc-cam.json` ({"version","host_sha256","extension_sha256"}) を読む
//!   2. host: 自分の版より新しければ、その版の Release の `alc-cam-host.exe` を落として SHA256 を確かめ、
//!      同じフォルダに `.new-<pid>` で書き、実行中の exe を `.old` へ rename してから `.new-<pid>` を exe へ rename する
//!      (Windows は実行中の exe を消せないが rename はできる)。新版は次の起動から。`.old` は次の起動で消す。
//!      配信中の host は見る人が居なくても起動したままなので、入れ替えたら見る人が居ないときに自分から終わり
//!      (`Plan::should_restart`、拡張へ `restart`)、拡張が起動し直して新版になる。force なら見る人を待たない
//!   3. 拡張: exe の隣の `extension\` (拠点で chrome://extensions から読み込んだフォルダ) の manifest.json より
//!      新しければ、`alc-cam-extension.zip` を落として SHA256 を確かめ、`extension.new-<pid>` に展開し、
//!      manifest の版と key (= 拡張 ID) を確かめてから `extension` と rename で入れ替える。
//!      見る人が居る間は入れ替えない (拡張の再読み込みで配信が切れるので後回しにし、見る人が 0 人になった巡で
//!      確認し直して入れる: `Plan`)。見る側の `force` (強制で切り替える) は見る人が居ても入れ替える。
//!      入れ替えたら拡張がディスクの manifest の版の違いに気づいて `chrome.runtime.reload()` する
//!   4. 拡張の manifest を、その PC の Chrome の版に合わせる (0.5.21〜。`fitted`)。Chrome 114 未満はサイドパネルを知らず、
//!      chrome://extensions に注意を出すので、`sidePanel` の権限と `side_panel` を除く。114 以降なら元に戻す (Chrome が上がった PC)。
//!      新しく入れるときは SHA256・版・ID を確かめた後に、版が同じでも確認のたびに見て、違うときだけ書き換える
//!      (= 拡張の読み込み直しは書き換えた 1 回だけ)。Chrome の版は拡張が update_check に付ける。分からなければ触らない
//!
//! どこで失敗しても今の版のまま (2 つ目の rename が失敗したら 1 つ目を戻す)。
//! 出る先は github.com と GitHub のファイル置き場 (*.githubusercontent.com) の https だけ (redirect 先も確かめる)。

use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const LATEST_URL: &str = "https://github.com/ippoan/alc-cam/releases/latest/download/alc-cam.json";
const RELEASE_BASE: &str = "https://github.com/ippoan/alc-cam/releases/download";
/// extension/manifest.json の key から決まる ID。違う拡張には入れ替えない
pub const EXT_ID: &str = "icmmpdjddlphkbokdalofdjpkcgfiggd";
const MAX_JSON: u64 = 64 * 1024;
const MAX_EXE: u64 = 64 * 1024 * 1024;
const MAX_ZIP: u64 = 16 * 1024 * 1024;
/// 展開後の合計 (zip 爆弾よけ)
const MAX_UNZIPPED: u64 = 64 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
/// サイドパネルのある Chrome
const SIDE_PANEL_CHROME: u32 = 114;

pub fn asset_url(version: &str, name: &str) -> String {
    format!("{RELEASE_BASE}/v{version}/{name}")
}

/// Release に置く `alc-cam.json`。host と拡張は同じ版で出す
#[derive(Debug, Deserialize)]
pub struct Release {
    pub version: String,
    pub host_sha256: String,
    pub extension_sha256: String,
    /// 32 ビット・Windows 7 向けの host (`alc-cam-host-x86.exe`、0.5.5〜)。それより前の Release には無い
    #[serde(default)]
    pub host_x86_sha256: String,
}

impl Release {
    /// この host が落とす exe の名前と SHA256 (32 ビットの host は x86 の exe。無い版は空)
    fn host_asset(&self, x86: bool) -> (&'static str, &str) {
        if x86 {
            ("alc-cam-host-x86.exe", &self.host_x86_sha256)
        } else {
            ("alc-cam-host.exe", &self.host_sha256)
        }
    }
}

/// この host が 32 ビット (Windows 7 の 32 ビット版の PC 向け。`i686-win7-windows-msvc`)
const X86: bool = cfg!(target_arch = "x86");

#[derive(Debug, PartialEq)]
pub enum Part {
    /// 今の版が最新 (または新しい)
    UpToDate,
    /// 入れ替えた (host は次の起動から、拡張は再読み込みで)
    Installed,
    /// 版はそのままで、manifest をこの PC の Chrome に合わせて書き換えた (拡張だけ。再読み込みで効く)
    Adjusted,
    /// 見る人が居るので後で (拡張だけ)
    Deferred,
    /// 拡張が決まった場所に無い (別の場所から読み込んでいる)。触らない
    Missing,
    /// 今の版のまま
    Failed(String),
}

#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub latest: String,
    pub host: Part,
    pub extension: Part,
}

/// `1.2.3` / `v1.2.3` だけ受ける (pre-release は付けない運用)
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let mut it = s.strip_prefix('v').unwrap_or(s).split('.').map(|p| p.parse::<u64>().ok());
    let v = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(v)
}

/// 読めない版は「新しくない」(入れ替えない)
pub fn is_newer(current: &str, latest: &str) -> bool {
    matches!((parse_version(current), parse_version(latest)), (Some(c), Some(l)) if l > c)
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// manifest の key (公開鍵 DER の base64) → 拡張 ID (SHA256 の先頭 16 バイトを 16 進にし 0-f を a-p に)
pub fn extension_id(key: &str) -> Option<String> {
    let der = base64::engine::general_purpose::STANDARD.decode(key.trim()).ok()?;
    let hex = sha256_hex(&der);
    Some(hex[..32].bytes().map(|c| (b'a' + (c as char).to_digit(16).unwrap() as u8) as char).collect())
}

/// https で、github.com か *.githubusercontent.com だけ
pub fn allowed_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").to_ascii_lowercase();
    !host.contains(['@', ':']) && (host == "github.com" || host.ends_with(".githubusercontent.com"))
}

pub trait Fetch {
    fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>, String>;
}

type Rename<'a> = &'a dyn Fn(&Path, &Path) -> io::Result<()>;

fn rename(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

/// exe の隣の、拠点で読み込む拡張のフォルダ
pub fn ext_dir(exe: &Path) -> PathBuf {
    exe.with_file_name("extension")
}

/// 確認して、新しければ host と拡張を入れ替える。`busy` は見る人が居るか (拡張の入れ替えを延ばす。force なら常に false を渡す)。
/// `chrome` は拡張が動いている Chrome の版 (分からなければ None)
pub fn check(fetch: &impl Fetch, current: &str, exe: &Path, chrome: Option<u32>, busy: &dyn Fn() -> bool) -> Result<Outcome, String> {
    check_with(fetch, current, exe, chrome, busy, &rename)
}

fn check_with(
    fetch: &impl Fetch,
    current: &str,
    exe: &Path,
    chrome: Option<u32>,
    busy: &dyn Fn() -> bool,
    rename: Rename,
) -> Result<Outcome, String> {
    let body = fetch.get(LATEST_URL, MAX_JSON)?;
    let rel: Release = serde_json::from_slice(&body).map_err(|e| format!("版の情報が読めません: {e}"))?;
    if parse_version(&rel.version).is_none() {
        return Err(format!("版の形が違います: {}", rel.version));
    }
    let host = if is_newer(current, &rel.version) {
        update_host(fetch, &rel, exe, rename).map_or_else(Part::Failed, |()| Part::Installed)
    } else {
        Part::UpToDate
    };
    let extension = update_extension(fetch, &rel, &ext_dir(exe), chrome, busy, rename).unwrap_or_else(Part::Failed);
    Ok(Outcome { latest: rel.version, host, extension })
}

fn download(fetch: &impl Fetch, rel: &Release, name: &str, sha: &str, limit: u64) -> Result<Vec<u8>, String> {
    let bin = fetch.get(&asset_url(&rel.version, name), limit)?;
    if !sha256_hex(&bin).eq_ignore_ascii_case(sha.trim()) {
        return Err(format!("v{} の {name} の SHA256 が合わないので入れ替えません", rel.version));
    }
    Ok(bin)
}

fn update_host(fetch: &impl Fetch, rel: &Release, exe: &Path, rename: Rename) -> Result<(), String> {
    update_host_as(fetch, rel, exe, rename, X86)
}

fn update_host_as(fetch: &impl Fetch, rel: &Release, exe: &Path, rename: Rename, x86: bool) -> Result<(), String> {
    let (name, sha) = rel.host_asset(x86);
    if sha.trim().is_empty() {
        return Err(format!("v{} には {name} がありません (今の版のまま)", rel.version));
    }
    // 前の確認で入れ替え済み (動いているのは古い版のまま、次の起動から): 落とし直さない
    if fs::read(exe).is_ok_and(|b| sha256_hex(&b).eq_ignore_ascii_case(sha.trim())) {
        return Ok(());
    }
    let bin = download(fetch, rel, name, sha, MAX_EXE)?;
    replace_with(exe, &bin, rename).map_err(|e| format!("host の入れ替えに失敗 (今の版のまま): {e}"))
}

#[derive(Deserialize)]
struct Manifest {
    version: String,
    #[serde(default)]
    key: String,
}

/// 入っている拡張 (exe の隣の `extension\`) の版。読めなければ None
pub fn extension_version(exe: &Path) -> Option<String> {
    read_manifest(&ext_dir(exe)).ok().map(|m| m.version)
}

fn read_manifest(dir: &Path) -> Result<Manifest, String> {
    let body = fs::read(dir.join("manifest.json")).map_err(|e| format!("manifest.json が読めません: {e}"))?;
    serde_json::from_slice(&body).map_err(|e| format!("manifest.json が読めません: {e}"))
}

/// manifest.json をその版の Chrome に合わせたもの。今のままでよい・Chrome の版が分からない・形が違うなら None
fn fitted(body: &[u8], chrome: Option<u32>) -> Option<Vec<u8>> {
    let chrome = chrome?;
    let before: Value = serde_json::from_slice(body).ok()?;
    let mut after = before.clone();
    let permissions = after.get_mut("permissions")?.as_array_mut()?;
    permissions.retain(|p| p != "sidePanel");
    if chrome < SIDE_PANEL_CHROME {
        after.as_object_mut()?.remove("side_panel");
    } else if before["permissions"].as_array()?.iter().any(|p| p == "sidePanel") && before.get("side_panel").is_some() {
        return None;
    } else {
        permissions.push("sidePanel".into());
        after["side_panel"] = json!({ "default_path": "panel.html" });
    }
    (after != before).then(|| serde_json::to_vec_pretty(&after).ok()).flatten()
}

/// 今入っている拡張 (版は最新) の manifest を Chrome に合わせる
fn adjust_extension(dir: &Path, cur: &Manifest, chrome: Option<u32>, busy: &dyn Fn() -> bool, rename: Rename) -> Result<Part, String> {
    let path = dir.join("manifest.json");
    let Some(body) = fs::read(&path).ok().and_then(|b| fitted(&b, chrome)) else { return Ok(Part::UpToDate) };
    if extension_id(&cur.key).as_deref() != Some(EXT_ID) {
        return Ok(Part::UpToDate);
    }
    if busy() {
        return Ok(Part::Deferred);
    }
    // 拡張のフォルダの外に書いてから置き換える (途中で落ちても元の manifest が残る。残りは `cleanup` が消す)
    let new = sibling(dir, &format!(".new-{}", std::process::id()));
    let res = fs::write(&new, body).and_then(|()| rename(&new, &path));
    let _ = fs::remove_file(&new);
    res.map(|()| Part::Adjusted).map_err(|e| format!("拡張の manifest.json を書き換えられません (今のまま): {e}"))
}

fn update_extension(
    fetch: &impl Fetch,
    rel: &Release,
    dir: &Path,
    chrome: Option<u32>,
    busy: &dyn Fn() -> bool,
    rename: Rename,
) -> Result<Part, String> {
    let Ok(cur) = read_manifest(dir) else { return Ok(Part::Missing) };
    if !is_newer(&cur.version, &rel.version) {
        return adjust_extension(dir, &cur, chrome, busy, rename);
    }
    if busy() {
        return Ok(Part::Deferred);
    }
    let zip = download(fetch, rel, "alc-cam-extension.zip", &rel.extension_sha256, MAX_ZIP)?;
    let staged = sibling(dir, &format!(".new-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staged);
    let res = (|| {
        unzip(&zip, &staged).map_err(|e| format!("拡張の zip を展開できません: {e}"))?;
        let m = read_manifest(&staged)?;
        if m.version != rel.version {
            return Err(format!("拡張の zip の版が {} です (v{} のはず)", m.version, rel.version));
        }
        if extension_id(&m.key).as_deref() != Some(EXT_ID) {
            return Err("拡張の zip の ID が違うので入れ替えません".into());
        }
        let path = staged.join("manifest.json");
        if let Some(body) = fs::read(&path).ok().and_then(|b| fitted(&b, chrome)) {
            fs::write(&path, body).map_err(|e| format!("拡張の manifest.json を書き換えられません: {e}"))?;
        }
        // 落としている間に見る人が来た
        if busy() {
            return Ok(Part::Deferred);
        }
        swap(dir, &staged, rename).map_err(|e| format!("拡張の入れ替えに失敗 (今の版のまま): {e}"))?;
        Ok(Part::Installed)
    })();
    let _ = fs::remove_dir_all(&staged);
    res
}

/// zip を `to` に展開する。フォルダの外を指す名前・大きすぎる中身は断る
fn unzip(zip: &[u8], to: &Path) -> io::Result<()> {
    let mut ar = zip::ZipArchive::new(Cursor::new(zip)).map_err(io::Error::other)?;
    let mut total = 0u64;
    for i in 0..ar.len() {
        let mut f = ar.by_index(i).map_err(io::Error::other)?;
        let Some(rel) = f.enclosed_name() else { return Err(io::Error::other("フォルダの外を指す名前があります")) };
        let path = to.join(rel);
        if f.is_dir() {
            fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        let mut out = fs::File::create(&path)?;
        total += io::copy(&mut (&mut f).take(MAX_UNZIPPED + 1 - total), &mut out)?;
        if total > MAX_UNZIPPED {
            return Err(io::Error::other("展開すると大きすぎます"));
        }
    }
    Ok(())
}

/// `dir` を `staged` に入れ替える (`dir` → `.old-<pid>`、`staged` → `dir`、失敗したら戻す)
fn swap(dir: &Path, staged: &Path, rename: Rename) -> io::Result<()> {
    let old = sibling(dir, &format!(".old-{}", std::process::id()));
    let _ = fs::remove_dir_all(&old);
    rename(dir, &old)?;
    if let Err(e) = rename(staged, dir) {
        let _ = rename(&old, dir);
        return Err(e);
    }
    let _ = fs::remove_dir_all(&old);
    Ok(())
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// `exe` を `bytes` に入れ替える。実行中の exe でもよい (Windows でも rename はできる)
fn replace_with(exe: &Path, bytes: &[u8], rename: Rename) -> io::Result<()> {
    let new = sibling(exe, &format!(".new-{}", std::process::id()));
    let res = (|| {
        let mut f = fs::File::create(&new)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        // 前回の .old がまだ動いている (消せない) なら別の名前に逃がす
        let mut old = sibling(exe, ".old");
        if old.exists() && fs::remove_file(&old).is_err() {
            old = sibling(exe, &format!(".old-{}", std::process::id()));
        }
        rename(exe, &old)?;
        if let Err(e) = rename(&new, exe) {
            let _ = rename(&old, exe);
            return Err(e);
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&new);
    }
    res
}

/// 前回の入れ替えの残り (exe の `.old*` / `.new-*`、拡張の `extension.old-*` / `extension.new-*`) を消す。
/// 動いている物は消えないので放っておく
pub fn cleanup(exe: &Path) {
    let (Some(dir), Some(name)) = (exe.parent(), exe.file_name().and_then(|n| n.to_str())) else { return };
    let Ok(entries) = fs::read_dir(dir) else { return };
    let prefixes = [format!("{name}.old"), format!("{name}.new-"), "extension.old-".into(), "extension.new-".into()];
    for e in entries.flatten() {
        let n = e.file_name();
        let Some(n) = n.to_str() else { continue };
        if prefixes.iter().any(|p| n.starts_with(p.as_str())) {
            let p = e.path();
            let _ = if p.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) };
        }
    }
}

/// 自己更新の段取り (main の巡が持つ)。確認は 1 本ずつ (確認中に重ねて来たものは force も捨てる)。
///
/// - 拡張を後回し (`Part::Deferred`) にしたら覚えておき、見る人が 0 人になった巡で確認し直して入れ替える (0.4.9〜。
///   0.4.8 までは拡張の 2 分後の確認し直しだけで、そのとき見る人が居ればまた後回しになり、見る人が絶えない拠点では
///   入れ替わらなかった。Refs ippoan/alc-app#837)
/// - 起動した時点でディスクの拡張が自分より古ければ (前の host が exe だけ入れ替えて起動し直した)、同じく待ちにする
/// - `force` (見る側の「強制で切り替える」) は見る人が居ても拡張を入れ替え、exe も見る人を待たずに起動し直す
#[derive(Debug, Default)]
pub struct Plan {
    /// 確認中なら Some(force)
    running: Option<bool>,
    /// 拡張を後回しにしている (見る人が 0 人になったら確認し直す)
    ext_waiting: bool,
    /// exe を入れ替えた (起動し直せば新しい版)
    host_installed: bool,
    /// 入れ替えた確認が force だった (見る人を待たずに起動し直す)
    forced: bool,
}

impl Plan {
    /// `extension` はディスクの拡張の版 (`extension_version`)
    pub fn new(host: &str, extension: Option<&str>) -> Self {
        Self { ext_waiting: extension.is_some_and(|e| is_newer(e, host)), ..Self::default() }
    }

    /// 頼まれた確認 (拡張の update_check・見る側の update)。始めるなら Some(force)
    pub fn request(&mut self, force: bool) -> Option<bool> {
        if self.running.is_some() {
            return None;
        }
        self.running = Some(force);
        Some(force)
    }

    /// 毎巡。後回しの拡張があり、見る人が 0 人で確認中でなければ確認し直す (始めるなら true)
    pub fn on_idle(&mut self, viewers: usize) -> bool {
        if !self.ext_waiting || viewers > 0 || self.running.is_some() {
            return false;
        }
        self.running = Some(false);
        true
    }

    /// 確認が終わった (`None` は版の情報も読めなかった・Windows 以外)
    pub fn finished(&mut self, outcome: Option<&Outcome>) {
        let force = self.running.take().unwrap_or(false);
        // 失敗・最新・入れた: どれも待ちは終わり (失敗を見る人 0 人のたびに繰り返さない)
        self.ext_waiting = outcome.is_some_and(|o| o.extension == Part::Deferred);
        if outcome.is_some_and(|o| o.host == Part::Installed) {
            self.host_installed = true;
            self.forced |= force;
        }
    }

    /// 入れ替えた exe で起動し直すときか。見る人が 1 人でも居れば待つ (映像を切らない。force なら待たない)。
    /// 拡張の入れ替え待ちがあれば、見る人 0 人の確認し直しを先に済ませる (起動し直すと拡張の待ちを持ち越せないため。
    /// 持ち越せなくても次の host は起動時に拡張の版で気づく)。確認中も待つ。
    /// config の無い host (確認のためだけに起動された) は拡張がすぐ切るので起動し直さない
    pub fn should_restart(&self, viewers: usize, relaying: bool) -> bool {
        self.host_installed && relaying && self.running.is_none() && (self.forced || (viewers == 0 && !self.ext_waiting))
    }
}

/// 拡張へ返す `update` の state と文言。`force` は見る人を待たずに入れ替えた確認
pub fn summarize(o: &Outcome, force: bool) -> (&'static str, String) {
    let v = &o.latest;
    let mut notes = Vec::new();
    for (what, part) in [("host", &o.host), ("拡張", &o.extension)] {
        match part {
            Part::Failed(e) => notes.push(e.clone()),
            Part::Installed if what == "host" && force => notes.push(format!("host を v{v} にしました (今すぐ起動し直します)")),
            Part::Installed if what == "host" => notes.push(format!("host を v{v} にしました (見る人が居ないときに起動し直します)")),
            Part::Installed => notes.push(format!("拡張を v{v} にしました (再読み込みします)")),
            Part::Adjusted => notes.push("拡張の設定をこの Chrome の版に合わせました (再読み込みします)".into()),
            Part::Deferred => notes.push(format!("拡張の v{v} は見る人が居なくなったら入れます")),
            Part::Missing => notes.push("拡張が host の隣の extension フォルダに無いので、拡張は更新しません".into()),
            Part::UpToDate => {}
        }
    }
    let state = if matches!(o.host, Part::Failed(_)) || matches!(o.extension, Part::Failed(_)) {
        "failed"
    } else if o.host == Part::Installed || matches!(o.extension, Part::Installed | Part::Adjusted) {
        "installed"
    } else if o.extension == Part::Deferred {
        "deferred"
    } else {
        "latest"
    };
    (state, notes.join(" / "))
}

/// 本物の GitHub。redirect は自分で辿り、行き先ごとに `allowed_url` を確かめる
pub struct GitHub {
    agent: ureq::Agent,
}

impl Default for GitHub {
    fn default() -> Self {
        let agent = ureq::Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .https_only(true)
            .timeout_global(Some(Duration::from_secs(300)))
            .user_agent(concat!("alc-cam-host/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Self { agent }
    }
}

impl Fetch for GitHub {
    fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>, String> {
        let mut url = url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            if !allowed_url(&url) {
                return Err("GitHub 以外へは繋ぎません".into());
            }
            let mut res = self.agent.get(&url).call().map_err(|e| format!("GitHub に繋がりません: {e}"))?;
            let status = res.status().as_u16();
            if (300..400).contains(&status) {
                url = res
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or("redirect 先がありません")?
                    .to_string();
                continue;
            }
            if status != 200 {
                return Err(format!("GitHub が {status} を返しました"));
            }
            let mut buf = Vec::new();
            res.body_mut()
                .as_reader()
                .take(limit + 1)
                .read_to_end(&mut buf)
                .map_err(|e| format!("受信に失敗: {e}"))?;
            if buf.len() as u64 > limit {
                return Err("大きすぎます".into());
            }
            return Ok(buf);
        }
        Err("redirect が多すぎます".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    /// extension/manifest.json の key
    fn real_key() -> String {
        let m: serde_json::Value = serde_json::from_str(include_str!("../../extension/manifest.json")).unwrap();
        m["key"].as_str().unwrap().to_string()
    }

    fn manifest(version: &str, key: &str) -> String {
        format!(r#"{{"manifest_version":3,"name":"alc-cam","version":"{version}","key":"{key}"}}"#)
    }

    fn make_zip(files: &[(&str, &str)]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, body) in files {
            w.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    struct Fake {
        files: HashMap<String, Vec<u8>>,
        asked: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(version: &str, exe: &[u8], ext: &[u8]) -> Self {
            Self::with_sha(version, exe, &sha256_hex(exe), ext, &sha256_hex(ext))
        }

        fn with_sha(version: &str, exe: &[u8], exe_sha: &str, ext: &[u8], ext_sha: &str) -> Self {
            let json = format!(r#"{{"version":"{version}","host_sha256":"{exe_sha}","extension_sha256":"{ext_sha}"}}"#);
            let files = HashMap::from([
                (LATEST_URL.to_string(), json.into_bytes()),
                (asset_url(version, "alc-cam-host.exe"), exe.to_vec()),
                (asset_url(version, "alc-cam-extension.zip"), ext.to_vec()),
            ]);
            Self { files, asked: RefCell::default() }
        }
    }

    impl Fetch for Fake {
        fn get(&self, url: &str, _limit: u64) -> Result<Vec<u8>, String> {
            self.asked.borrow_mut().push(url.to_string());
            self.files.get(url).cloned().ok_or_else(|| "404".into())
        }
    }

    /// `alc-cam-host.exe` (中身 v0.3.0) と `extension/` (manifest は v0.3.0) の入ったフォルダ
    fn site(name: &str) -> (PathBuf, PathBuf) {
        let d = std::env::temp_dir().join(format!("alc-cam-update-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("extension")).unwrap();
        fs::write(d.join("extension/manifest.json"), manifest("0.3.0", &real_key())).unwrap();
        fs::write(d.join("extension/background.js"), "old").unwrap();
        let exe = d.join("alc-cam-host.exe");
        fs::write(&exe, b"v0.3.0").unwrap();
        (d, exe)
    }

    fn names(d: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(d).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
        v.sort();
        v
    }

    fn new_ext(version: &str) -> Vec<u8> {
        make_zip(&[("manifest.json", &manifest(version, &real_key())), ("background.js", "new"), ("lib/host.js", "x")])
    }

    const IDLE: &dyn Fn() -> bool = &|| false;
    const BUSY: &dyn Fn() -> bool = &|| true;

    fn done(host: Part, extension: Part) -> Outcome {
        Outcome { latest: "0.3.1".into(), host, extension }
    }

    #[test]
    fn restarts_only_when_nobody_watches() {
        let mut p = Plan::default();
        assert_eq!(p.request(false), Some(false));
        // 確認中に重ねて来たものは捨てる
        assert_eq!(p.request(true), None);
        assert!(!p.should_restart(0, true));
        p.finished(Some(&done(Part::Installed, Part::UpToDate)));
        assert!(p.should_restart(0, true));
        // 見る人が居る間は待つ・確認のためだけの host は起動し直さない
        assert!(!p.should_restart(1, true));
        assert!(!p.should_restart(0, false));
        // 入れ替えていない
        let mut p = Plan::default();
        p.request(false);
        p.finished(Some(&done(Part::UpToDate, Part::UpToDate)));
        assert!(!p.should_restart(0, true));
        p.request(false);
        p.finished(None);
        assert!(!p.should_restart(0, true));
    }

    #[test]
    fn deferred_extension_is_rechecked_when_nobody_watches() {
        let (d, exe) = site("idle");
        let fake = Fake::new("0.3.1", b"v0.3.1", &new_ext("0.3.1"));
        let mut p = Plan::new("0.3.0", extension_version(&exe).as_deref());
        assert!(!p.on_idle(0), "拡張は host と同じ版");

        // 見る人が居るので拡張は後回し。exe は入れ替えたが、起動し直すのは拡張を入れてから
        assert_eq!(p.request(false), Some(false));
        let o = check(&fake, "0.3.0", &exe, None, BUSY).unwrap();
        assert_eq!((&o.host, &o.extension), (&Part::Installed, &Part::Deferred));
        p.finished(Some(&o));
        assert!(!p.on_idle(1), "まだ見ている");
        assert!(!p.should_restart(0, true), "拡張の確認し直しが先");

        // 0 人になった巡で 1 回だけ確認し直す (確認中に重ねない)
        assert!(p.on_idle(0));
        assert!(!p.on_idle(0));
        assert_eq!(p.request(false), None);
        assert!(!p.should_restart(0, true), "確認中");
        let o = check(&fake, "0.3.0", &exe, None, IDLE).unwrap();
        assert_eq!(o.extension, Part::Installed);
        assert_eq!(fs::read_to_string(d.join("extension/background.js")).unwrap(), "new");
        p.finished(Some(&o));
        assert!(!p.on_idle(0), "入れたら待ちは終わり");
        assert!(p.should_restart(0, true));
    }

    #[test]
    fn recheck_that_meets_a_viewer_waits_again_and_failure_ends_waiting() {
        let mut p = Plan::default();
        p.request(false);
        p.finished(Some(&done(Part::UpToDate, Part::Deferred)));
        assert!(p.on_idle(0));
        // 確認の間に見る人が来た: また待ち
        p.finished(Some(&done(Part::UpToDate, Part::Deferred)));
        assert!(!p.on_idle(1));
        assert!(p.on_idle(0));
        // 失敗したら 0 人のたびに繰り返さない
        p.finished(Some(&done(Part::UpToDate, Part::Failed("x".into()))));
        assert!(!p.on_idle(0));
        p.request(false);
        p.finished(Some(&done(Part::UpToDate, Part::Deferred)));
        p.request(false);
        p.finished(None);
        assert!(!p.on_idle(0));
    }

    #[test]
    fn new_host_notices_older_extension_on_start() {
        // 前の host が exe だけ入れ替えて起動し直した (拡張は後回しのまま)
        let mut p = Plan::new("0.3.1", Some("0.3.0"));
        assert!(!p.on_idle(1));
        assert!(p.on_idle(0));
        assert!(!Plan::new("0.3.1", Some("0.3.1")).on_idle(0));
        assert!(!Plan::new("0.3.1", None).on_idle(0));
    }

    #[test]
    fn force_replaces_both_while_watched() {
        let (d, exe) = site("force");
        let fake = Fake::new("0.3.1", b"v0.3.1", &new_ext("0.3.1"));
        let mut p = Plan::default();
        assert_eq!(p.request(true), Some(true));
        // force の確認は見る人を数えない (main は busy に常に false を渡す)
        let o = check(&fake, "0.3.0", &exe, None, IDLE).unwrap();
        assert_eq!((&o.host, &o.extension), (&Part::Installed, &Part::Installed));
        assert!(summarize(&o, true).1.contains("今すぐ起動し直します"));
        assert_eq!(fs::read_to_string(d.join("extension/background.js")).unwrap(), "new");
        p.finished(Some(&o));
        // 見る人が居ても起動し直す
        assert!(p.should_restart(2, true));
        assert!(!p.should_restart(2, false));
        assert!(!p.on_idle(0));
    }

    #[test]
    fn compares_versions() {
        assert_eq!(parse_version("v0.3.0"), Some((0, 3, 0)));
        assert_eq!(parse_version("0.10.2"), Some((0, 10, 2)));
        assert_eq!(parse_version("0.3"), None);
        assert_eq!(parse_version("0.3.0.1"), None);
        assert_eq!(parse_version("0.3.0-rc1"), None);
        assert!(is_newer("0.3.0", "0.3.1"));
        assert!(is_newer("0.3.0", "v0.10.0")); // 文字列比較なら負ける
        assert!(is_newer("0.9.9", "1.0.0"));
        assert!(!is_newer("0.3.0", "0.3.0"));
        assert!(!is_newer("0.3.1", "0.3.0"));
        assert!(!is_newer("0.3.0", "abc"));
    }

    #[test]
    fn extension_id_matches_manifest_key() {
        assert_eq!(extension_id(&real_key()).as_deref(), Some(EXT_ID));
        assert_eq!(extension_id("!!"), None);
    }

    #[test]
    fn allows_only_github_https() {
        assert!(allowed_url(LATEST_URL));
        assert!(allowed_url("https://objects.githubusercontent.com/x?y=1"));
        assert!(allowed_url("https://release-assets.githubusercontent.com/x"));
        assert!(!allowed_url("http://github.com/x"));
        assert!(!allowed_url("https://github.com.evil.example/x"));
        assert!(!allowed_url("https://evil.example/github.com"));
        assert!(!allowed_url("https://github.com@evil.example/x"));
        assert!(!allowed_url("https://github.com:8443/x"));
        assert!(!allowed_url("https://githubusercontent.com.evil.example/"));
    }

    #[test]
    fn installs_both_and_cleans_up() {
        let (d, exe) = site("install");
        let fake = Fake::new("0.3.1", b"v0.3.1", &new_ext("0.3.1"));
        let o = check(&fake, "0.3.0", &exe, None, IDLE).unwrap();
        assert_eq!(o, Outcome { latest: "0.3.1".into(), host: Part::Installed, extension: Part::Installed });
        assert_eq!(summarize(&o, false).0, "installed");
        assert_eq!(fs::read(&exe).unwrap(), b"v0.3.1");
        assert_eq!(fs::read_to_string(d.join("extension/background.js")).unwrap(), "new");
        assert_eq!(fs::read_to_string(d.join("extension/lib/host.js")).unwrap(), "x");
        // 拡張の作業フォルダは残らず、exe の .old だけ残る (動いている間は消せないので次の起動で消す)
        assert_eq!(names(&d), ["alc-cam-host.exe", "alc-cam-host.exe.old", "extension"]);
        cleanup(&exe);
        assert_eq!(names(&d), ["alc-cam-host.exe", "extension"]);
    }

    #[test]
    fn up_to_date_does_not_download() {
        let (_, exe) = site("same");
        let fake = Fake::new("0.3.0", b"x", b"x");
        let o = check(&fake, "0.3.0", &exe, None, IDLE).unwrap();
        assert_eq!((o.host, o.extension), (Part::UpToDate, Part::UpToDate));
        assert_eq!(*fake.asked.borrow(), vec![LATEST_URL.to_string()]);
    }

    #[test]
    fn extension_waits_while_watched() {
        let (d, exe) = site("busy");
        let fake = Fake::new("0.3.1", b"v0.3.1", &new_ext("0.3.1"));
        let o = check(&fake, "0.3.0", &exe, None, BUSY).unwrap();
        // host は入れ替える (次の起動から)。拡張は落としもしない
        assert_eq!((&o.host, &o.extension), (&Part::Installed, &Part::Deferred));
        assert_eq!(summarize(&o, false).0, "installed");
        assert!(!fake.asked.borrow().iter().any(|u| u.ends_with(".zip")));
        assert_eq!(fs::read_to_string(d.join("extension/background.js")).unwrap(), "old");

        // 見る人が居るまま確認し直す: 入れ替え済みの exe は落とし直さない
        fake.asked.borrow_mut().clear();
        let o = check(&fake, "0.3.0", &exe, None, BUSY).unwrap();
        assert_eq!((&o.host, &o.extension), (&Part::Installed, &Part::Deferred));
        assert_eq!(*fake.asked.borrow(), vec![LATEST_URL.to_string()]);

        // host が既に新しく、拡張だけ待ち
        let o = check(&fake, "0.3.1", &exe, None, BUSY).unwrap();
        assert_eq!(summarize(&o, false).0, "deferred");
    }

    #[test]
    fn sha_mismatch_keeps_current() {
        let (d, exe) = site("sha");
        let fake = Fake::with_sha("0.3.1", b"tampered", &sha256_hex(b"other"), &new_ext("0.3.1"), &sha256_hex(b"other"));
        let o = check(&fake, "0.3.0", &exe, None, IDLE).unwrap();
        assert!(matches!(&o.host, Part::Failed(e) if e.contains("SHA256")));
        assert!(matches!(&o.extension, Part::Failed(e) if e.contains("SHA256")));
        assert_eq!(summarize(&o, false).0, "failed");
        assert_eq!(fs::read(&exe).unwrap(), b"v0.3.0");
        assert_eq!(fs::read_to_string(d.join("extension/background.js")).unwrap(), "old");
        assert_eq!(names(&d), ["alc-cam-host.exe", "extension"]);
    }

    #[test]
    fn wrong_extension_id_or_version_is_refused() {
        let (d, exe) = site("id");
        let other_key = base64::engine::general_purpose::STANDARD.encode(b"another key");
        for (zip, what) in [
            (make_zip(&[("manifest.json", &manifest("0.3.1", &other_key))]), "ID"),
            (make_zip(&[("manifest.json", &manifest("0.3.1", ""))]), "ID"),
            (make_zip(&[("manifest.json", &manifest("0.3.2", &real_key()))]), "版"),
            (make_zip(&[("background.js", "no manifest")]), "manifest"),
            (make_zip(&[("../escape.js", "x")]), "展開"),
        ] {
            let fake = Fake::new("0.3.1", b"v0.3.1", &zip);
            let o = check(&fake, "0.3.1", &exe, None, IDLE).unwrap();
            assert!(matches!(&o.extension, Part::Failed(e) if e.contains(what)), "{what}: {o:?}");
            assert_eq!(fs::read_to_string(d.join("extension/background.js")).unwrap(), "old");
            assert_eq!(names(&d), ["alc-cam-host.exe", "extension"]);
        }
        assert!(!d.parent().unwrap().join("escape.js").exists());
    }

    const REAL_MANIFEST: &str = include_str!("../../extension/manifest.json");

    fn real_manifest(version: &str) -> Value {
        let mut m: Value = serde_json::from_str(REAL_MANIFEST).unwrap();
        m["version"] = version.into();
        m
    }

    fn on_disk(d: &Path) -> Value {
        serde_json::from_slice(&fs::read(d.join("extension/manifest.json")).unwrap()).unwrap()
    }

    /// 権限の並びは意味が無いので揃える
    fn sorted(mut m: Value) -> Value {
        m["permissions"].as_array_mut().unwrap().sort_by_key(|p| p.to_string());
        m
    }

    #[test]
    fn manifest_fits_the_chrome_version_and_back() {
        let full = real_manifest("0.3.1");
        let bytes = |m: &Value| serde_json::to_vec(m).unwrap();
        let old: Value = serde_json::from_slice(&fitted(&bytes(&full), Some(109)).unwrap()).unwrap();
        // 除くのは 2 つだけ。ほか (key = ID・版・ほかの権限) はそのまま
        let mut want = full.clone();
        want.as_object_mut().unwrap().remove("side_panel");
        want["permissions"].as_array_mut().unwrap().retain(|p| p != "sidePanel");
        assert_eq!(old, want);
        assert_eq!(old["key"], full["key"]);
        assert!(!old.to_string().to_lowercase().contains("sidepanel"));
        // Chrome が上がったら、配っている物と同じに戻る
        let back: Value = serde_json::from_slice(&fitted(&bytes(&old), Some(114)).unwrap()).unwrap();
        assert_eq!(sorted(back), sorted(full.clone()));
        // 合っている・版が分からない・形が違うなら触らない
        assert_eq!(fitted(&bytes(&full), Some(114)), None);
        assert_eq!(fitted(&bytes(&full), Some(150)), None);
        assert_eq!(fitted(&bytes(&old), Some(113)), None);
        assert_eq!(fitted(&bytes(&full), None), None);
        assert_eq!(fitted(&bytes(&old), None), None);
        for body in ["", "[]", "{}", r#"{"permissions":"x"}"#] {
            assert_eq!(fitted(body.as_bytes(), Some(109)), None, "{body}");
        }
    }

    #[test]
    fn same_version_is_adjusted_only_once() {
        let (d, exe) = site("adjust");
        // 古い host が 0.3.1 の拡張をそのまま入れた後
        fs::write(d.join("extension/manifest.json"), real_manifest("0.3.1").to_string()).unwrap();
        let fake = Fake::new("0.3.1", b"x", b"x");
        let run = |chrome, busy| check(&fake, "0.3.1", &exe, chrome, busy).unwrap().extension;
        assert_eq!(run(None, IDLE), Part::UpToDate);
        assert_eq!(run(Some(109), BUSY), Part::Deferred);
        assert_eq!(on_disk(&d), real_manifest("0.3.1"));
        assert_eq!(run(Some(109), IDLE), Part::Adjusted);
        assert!(on_disk(&d).get("side_panel").is_none());
        assert_eq!(extension_version(&exe).as_deref(), Some("0.3.1"));
        // 2 回目からは何もしない (拡張の読み込み直しが繰り返されない)
        assert_eq!(run(Some(109), IDLE), Part::UpToDate);
        assert_eq!(run(None, IDLE), Part::UpToDate);
        // Chrome が上がったら 1 回だけ戻す
        assert_eq!(run(Some(120), IDLE), Part::Adjusted);
        assert_eq!(sorted(on_disk(&d)), sorted(real_manifest("0.3.1")));
        assert_eq!(run(Some(120), IDLE), Part::UpToDate);
        // ほかのファイルと exe はそのまま。zip も exe も落とさない
        assert_eq!(fs::read_to_string(d.join("extension/background.js")).unwrap(), "old");
        assert_eq!(names(&d), ["alc-cam-host.exe", "extension"]);
        assert_eq!(names(&d.join("extension")), ["background.js", "manifest.json"]);
        assert!(fake.asked.borrow().iter().all(|u| u == LATEST_URL));
        let o = Outcome { latest: "0.3.1".into(), host: Part::UpToDate, extension: Part::Adjusted };
        assert_eq!(summarize(&o, false).0, "installed");
    }

    #[test]
    fn new_version_is_installed_already_fitted() {
        let zip = make_zip(&[("manifest.json", &real_manifest("0.3.1").to_string()), ("background.js", "new")]);
        for (chrome, has_side_panel) in [(Some(109), false), (Some(114), true), (None, true)] {
            let (d, exe) = site("fit-new");
            // SHA256 は配っている zip のまま照合する
            let fake = Fake::new("0.3.1", b"v0.3.1", &zip);
            assert_eq!(check(&fake, "0.3.0", &exe, chrome, IDLE).unwrap().extension, Part::Installed);
            assert_eq!(on_disk(&d).get("side_panel").is_some(), has_side_panel, "{chrome:?}");
            assert_eq!(fs::read_to_string(d.join("extension/background.js")).unwrap(), "new");
            // 続けて確認しても書き換えない
            assert_eq!(check(&fake, "0.3.1", &exe, chrome, IDLE).unwrap().extension, Part::UpToDate);
        }
    }

    #[test]
    fn failed_adjust_keeps_the_manifest_and_other_extensions_are_left_alone() {
        let (d, exe) = site("adjust-fail");
        let full = real_manifest("0.3.1").to_string();
        fs::write(d.join("extension/manifest.json"), &full).unwrap();
        let fake = Fake::new("0.3.1", b"x", b"x");
        let fail = |_: &Path, _: &Path| Err(io::Error::other("busy"));
        let o = check_with(&fake, "0.3.1", &exe, Some(109), IDLE, &fail).unwrap();
        assert!(matches!(o.extension, Part::Failed(_)));
        assert_eq!(fs::read_to_string(d.join("extension/manifest.json")).unwrap(), full);
        assert_eq!(names(&d), ["alc-cam-host.exe", "extension"]);
        // 別の ID の拡張
        let mut other = real_manifest("0.3.1");
        other["key"] = base64::engine::general_purpose::STANDARD.encode(b"another key").into();
        fs::write(d.join("extension/manifest.json"), other.to_string()).unwrap();
        assert_eq!(check(&fake, "0.3.1", &exe, Some(109), IDLE).unwrap().extension, Part::UpToDate);
        assert_eq!(on_disk(&d), other);
    }

    #[test]
    fn missing_extension_dir_is_left_alone() {
        let (d, exe) = site("missing-ext");
        fs::remove_dir_all(d.join("extension")).unwrap();
        let fake = Fake::new("0.3.0", b"x", &new_ext("0.3.0"));
        let o = check(&fake, "0.3.0", &exe, None, IDLE).unwrap();
        assert_eq!(o.extension, Part::Missing);
        assert_eq!(summarize(&o, false).0, "latest");
        assert!(!d.join("extension").exists());
    }

    #[test]
    fn broken_release_keeps_current() {
        let (d, exe) = site("broken");
        let mut fake = Fake::new("0.3.1", b"", b"");
        fake.files.insert(LATEST_URL.into(), b"<html>".to_vec());
        assert!(check(&fake, "0.3.0", &exe, None, IDLE).is_err());
        fake.files.insert(LATEST_URL.into(), br#"{"version":"latest","host_sha256":"","extension_sha256":""}"#.to_vec());
        assert!(check(&fake, "0.3.0", &exe, None, IDLE).is_err());
        fake.files.clear();
        assert!(check(&fake, "0.3.0", &exe, None, IDLE).is_err());
        assert_eq!(fs::read(&exe).unwrap(), b"v0.3.0");
        assert_eq!(names(&d), ["alc-cam-host.exe", "extension"]);
    }

    /// 1 回目 (今の物 → .old) は通し、2 回目 (新しい物 → 今の場所) だけ落とす rename
    fn fail_second(calls: &RefCell<u32>) -> impl Fn(&Path, &Path) -> io::Result<()> + '_ {
        move |from, to| {
            *calls.borrow_mut() += 1;
            if *calls.borrow() % 3 == 2 {
                return Err(io::Error::other("busy"));
            }
            fs::rename(from, to)
        }
    }

    #[test]
    fn failed_second_rename_restores_both() {
        let (d, exe) = site("rollback");
        let fake = Fake::new("0.3.1", b"v0.3.1", &new_ext("0.3.1"));
        let calls = RefCell::new(0);
        let o = check_with(&fake, "0.3.0", &exe, None, IDLE, &fail_second(&calls)).unwrap();
        assert!(matches!(o.host, Part::Failed(_)) && matches!(o.extension, Part::Failed(_)), "{o:?}");
        // host・拡張それぞれ 3 回 (退ける・置く (失敗)・戻す)
        assert_eq!(*calls.borrow(), 6);
        assert_eq!(fs::read(&exe).unwrap(), b"v0.3.0");
        assert_eq!(fs::read_to_string(d.join("extension/background.js")).unwrap(), "old");
        assert_eq!(names(&d), ["alc-cam-host.exe", "extension"]);
    }

    #[test]
    fn busy_old_exe_is_sidestepped() {
        let (d, exe) = site("busy-old");
        // 消せない .old (中身のあるフォルダ) が居ても .old-<pid> に逃がして入れ替える
        fs::create_dir_all(d.join("alc-cam-host.exe.old/x")).unwrap();
        replace_with(&exe, b"v3", &rename).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"v3");
        assert_eq!(fs::read(d.join(format!("alc-cam-host.exe.old-{}", std::process::id()))).unwrap(), b"v0.3.0");
    }

    #[test]
    fn missing_exe_leaves_nothing() {
        let (d, exe) = site("missing-exe");
        fs::remove_file(&exe).unwrap();
        assert!(replace_with(&exe, b"new", &rename).is_err());
        assert_eq!(names(&d), ["extension"]);
    }

    /// 本物の GitHub (github.com → *.githubusercontent.com の redirect) を辿れること。
    /// ネットワークが要るので既定では走らない: cargo test -p alc-cam-host -- --ignored real_github
    #[test]
    #[ignore]
    fn real_github_follows_redirects() {
        let gh = GitHub::default();
        let zip = gh.get(&asset_url("0.2.0", "alc-cam-windows.zip"), MAX_EXE).unwrap();
        assert_eq!(&zip[..2], b"PK");
        assert!(gh.get(&asset_url("0.2.0", "no-such-file"), MAX_JSON).unwrap_err().contains("404"));
        assert!(gh.get(&asset_url("0.2.0", "alc-cam-windows.zip"), 16).unwrap_err().contains("大きすぎ"));
    }

    #[test]
    fn x86_host_takes_the_x86_exe() {
        let (d, exe) = site("x86");
        let rel = Release {
            version: "0.5.5".into(),
            host_sha256: sha256_hex(b"x64"),
            extension_sha256: String::new(),
            host_x86_sha256: sha256_hex(b"x86"),
        };
        let fake = Fake {
            files: HashMap::from([
                (asset_url("0.5.5", "alc-cam-host.exe"), b"x64".to_vec()),
                (asset_url("0.5.5", "alc-cam-host-x86.exe"), b"x86".to_vec()),
            ]),
            asked: RefCell::default(),
        };
        let rename = |a: &Path, b: &Path| fs::rename(a, b);
        update_host_as(&fake, &rel, &exe, &rename, true).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"x86");
        assert_eq!(*fake.asked.borrow(), [asset_url("0.5.5", "alc-cam-host-x86.exe")]);
        // 64 ビットの host は今までどおり alc-cam-host.exe
        update_host_as(&fake, &rel, &exe, &rename, false).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"x64");
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn x86_host_keeps_its_version_when_the_release_has_no_x86_exe() {
        let (d, exe) = site("x86-none");
        // 0.5.4 までの Release (alc-cam.json に host_x86_sha256 が無い)
        let rel: Release = serde_json::from_str(r#"{"version":"0.5.4","host_sha256":"aa","extension_sha256":"bb"}"#).unwrap();
        assert_eq!(rel.host_x86_sha256, "");
        let fake = Fake { files: HashMap::new(), asked: RefCell::default() };
        let err = update_host_as(&fake, &rel, &exe, &|a: &Path, b: &Path| fs::rename(a, b), true).unwrap_err();
        assert!(err.contains("alc-cam-host-x86.exe がありません"), "{err}");
        assert!(fake.asked.borrow().is_empty());
        assert_eq!(fs::read(&exe).unwrap(), b"v0.3.0");
        let _ = fs::remove_dir_all(d);
    }
}
