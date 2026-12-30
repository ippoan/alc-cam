//! Chrome native messaging の枠: 4 バイト (native endian = x86 では little endian) の長さ + UTF-8 JSON。
//! stdout にはこの枠以外を書かない (ログは stderr)。

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Chrome が host へ送れる 1 通の上限は 4GB。ここで受ける大きなものは印刷の PDF (`print_pdf`、base64) だけ
const MAX_IN: usize = 32 * 1024 * 1024;

/// 拡張 → host。`viewer_id` は cam-room の DO が見る人ごとに付ける。
/// 無い (古い拡張・v1 の部屋) ときは "" = 見る人 1 人として扱う
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum In {
    Config {
        rtsp_url: String,
        stun: String,
        /// 録画の画面のカメラ名 (0.5.15〜。SD のいちばん上のフォルダを選ぶ手がかり。古い拡張は送らない)
        #[serde(default)]
        name: String,
    },
    /// 見る人が入ってきた: その人への offer を作る
    Start {
        #[serde(default)]
        viewer_id: String,
    },
    /// 見る人が出ていった: その人の分を畳む (最後の 1 人ならカメラも)
    Stop {
        #[serde(default)]
        viewer_id: String,
    },
    SdpAnswer {
        #[serde(default)]
        viewer_id: String,
        sdp: String,
    },
    IceCandidate {
        #[serde(default)]
        viewer_id: String,
        candidate: Value,
    },
    /// GitHub の最新 Release を見て、新しければ exe を入れ替える (次の起動から新版)。config は要らない。
    /// `chrome` は拡張が動いている Chrome の版 (0.5.21〜。拡張の manifest をそれに合わせる)
    UpdateCheck {
        #[serde(default)]
        chrome: Option<u32>,
    },
    /// リモートポインタの 1 通 (0.5.2〜)。拠点 PC の画面共有の見る側 (管理者) から、画面共有のデータチャネル →
    /// alc の画面 → 拡張 (`cam_pointer`) と中継されて来る。中身はデータチャネル `pointer` と同じ形 (`{"t":"move","x","y"}` 等)。
    /// `viewer_id` は送り手ごとの id (色を分ける)。config は要らない (カメラの無い PC でも拡張がこのためだけに起動する)
    Pointer {
        #[serde(default)]
        viewer_id: String,
        pointer: Value,
    },
    /// IDIS の NVR の録画のある日 (0.5.8〜)。`id` は拡張が付ける要求の印で、答え (`idis_days` / `idis_error`) に付けて返す。
    /// 接続先と資格情報は `nvr` (0.5.10〜。拡張が担当カメラの NVR のチャンネルの RTSP の設定から作る) か、無ければ host の
    /// `idis.json`。`names` はカメラ 0, 1, … の表示名 (担当カメラの名前。無ければ idis.json の cameras)。config は要らない
    IdisList {
        id: String,
        #[serde(default)]
        nvr: Option<IdisNvr>,
        #[serde(default)]
        names: Vec<String>,
    },
    /// その日 (`YYYY-MM-DD`) の 0〜23 時ごとの録画のあるカメラ → `idis_hours`
    IdisListDay {
        id: String,
        date: String,
        #[serde(default)]
        nvr: Option<IdisNvr>,
        #[serde(default)]
        names: Vec<String>,
    },
    /// カメラ `cam` (0 始まり = CH1) の `from`〜`to` (`YYYY-MM-DD HH:MM[:SS]`、NVR の時計) を MP4 にして host の PC に保存する。
    /// 途中は `idis_progress`、終わりは `idis_done` (保存したパス) か `idis_error`
    IdisFetch {
        id: String,
        cam: u32,
        from: String,
        to: String,
        #[serde(default)]
        nvr: Option<IdisNvr>,
        #[serde(default)]
        names: Vec<String>,
    },
    /// 取り出しを止める (書きかけは消す。`idis_error` で「取り消しました」)
    IdisCancel { id: String },
    /// 旧アルコール検知機の `<dir>/tdata`・`<dir>/tdata_old`・`<dir>` 直下 (0.5.19〜) の直近 7 日分を読む (0.5.18〜)。答えは `legacy_alc_files` か
    /// `legacy_alc_error`。config は要らない (拡張がこのためだけに起動する)
    LegacyAlcRead { id: String, dir: String },
    /// そのフォルダを Windows の窓で選んでもらう (0.5.20〜)。`dir` は最初に開く場所 (空でよい)。答えは `legacy_alc_picked` か
    /// `legacy_alc_error`。config は要らない
    LegacyAlcPick {
        id: String,
        #[serde(default)]
        dir: String,
    },
    /// PDF をプリンターへ IPP で送る (0.5.22〜。`print`)。`printer` は `a.b.c.d` か `a.b.c.d:631` (LAN のアドレスだけ)、
    /// `pdf_base64` は PDF の標準 base64。答えは `print_done` か `print_error`。config は要らない (拡張がこのためだけに起動する)
    PrintPdf {
        id: String,
        printer: String,
        pdf_base64: String,
        #[serde(default)]
        job_name: String,
        /// 片面・両面 (長辺綴じ / 短辺綴じ) (0.5.23〜)。端末ごとに管理画面で決める。無い (0.5.22 の拡張) ときは片面
        #[serde(default)]
        sides: Sides,
        /// 用紙に合わせて縮小する (IPP の `print-scaling` = `fit`、0.5.24〜)。端末ごとに管理画面で決める。無い (0.5.23 以前の拡張) ときは true
        #[serde(default = "default_true")]
        fit: bool,
        /// 送り方 (0.5.26〜)。端末ごとに管理画面で決める。無い (0.5.25 以前の拡張) ときは IPP
        #[serde(default)]
        protocol: Protocol,
    },
    /// プリンターの機種名と扱える形式を IPP の Get-Printer-Attributes で聞く (0.5.27〜。`print`)。`printer` は `print_pdf` と同じ規則。
    /// 答えは `printer_info` (繋がらない・読めないときも機種名 null・形式は空で返す) か、宛先が違えば `print_error`。config は要らない
    PrinterInfo { id: String, printer: String },
    /// USB の端末のファームを書き直す (0.5.30〜。`flash`)。`target` は端末の種類 (`station-c6`)、`serial` は端末が 2 台以上あるときに
    /// 選ぶ USB のシリアル番号。答えは `flash_done` か `flash_error`。config は要らない (拡張がこのためだけに起動する)
    FlashDevice {
        id: String,
        target: String,
        #[serde(default)]
        serial: Option<String>,
    },
    /// つながっている USB の端末を数秒見て、`flash_devices` で返す (0.5.30〜)。ポートは開かないので、使用中でも取り合わない
    FlashCheck { id: String },
    /// USB の端末を 1 回再起動させて状態を聞く (0.5.30〜。`diag`)。引数は `flash_device` と同じ。答えは `diag_done` か `flash_error`
    DiagDevice {
        id: String,
        target: String,
        #[serde(default)]
        serial: Option<String>,
    },
    /// 携帯で点呼のビーコン (0.5.28〜。`phone_tenko`)。`value` (16 進 16 桁) を `until_ms` (この PC の unix ミリ秒) まで出し続け、
    /// 受けた答えを 1 秒ごとに `heard`、止まった・出し直したを `state` で返す。差し替えも同じ。config は要らない (拡張がこのためだけに起動する)
    Beacon { value: String, until_ms: u64 },
    /// この PC で携帯で点呼が使えるか (0.5.28〜)。答えは `phone_tenko_status`。config は要らない
    PhoneTenkoStatus { id: String },
    /// この PC の Windows の System ログのうち、USB・電源・起動・ドライバ・ネットワークの行を読む (0.5.33〜。`win_log`)。期間は UTC の
    /// ミリ秒で、幅は 48 時間まで。答えは `windows_log` か `windows_log_error`。config は要らない (拡張がこのためだけに起動する)
    WindowsLogRead { id: String, from_ms: i64, to_ms: i64 },
    /// この PC につながっている COM ポートと USB の機械を並べる (0.5.34〜。`usb_ports`)。答えは `usb_ports` か `usb_ports_error`。
    /// config は要らない (拡張がこのためだけに起動する)
    UsbPorts { id: String },
}

fn default_true() -> bool {
    true
}

/// 印刷の片面・両面 (`print_pdf` の `sides`、0.5.23〜)。値は IPP の `sides` の keyword と同じ綴り
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Sides {
    #[default]
    OneSided,
    TwoSidedLongEdge,
    TwoSidedShortEdge,
}

/// 印刷の送り方 (`print_pdf` の `protocol`、0.5.26〜)。`ipp` は 631 へ IPP の Print-Job、`lpr` は同じ IP の 515 へ LPR (RFC 1179)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Ipp,
    Lpr,
}

/// 拡張が渡す NVR の接続先 (0.5.10〜)。担当カメラの NVR のチャンネルの RTSP と同じ host・ユーザー名・パスワード
/// (DirectIP は RTSP と同じアカウント)。port は DirectIP の 8016 (無ければ)
#[derive(Clone, PartialEq, Deserialize)]
pub struct IdisNvr {
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub password: String,
}

/// パスワードをログに出さない
impl std::fmt::Debug for IdisNvr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdisNvr").field("host", &self.host).field("port", &self.port).field("user", &self.user).finish_non_exhaustive()
    }
}

/// 録画のある 1 日 (`idis_days`)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IdisDay {
    pub date: String,
    /// 録画のあるカメラ (0 始まり)
    pub cams: Vec<u32>,
}

/// 旧検知機のファイル 1 本 (`legacy_alc_files`)。`data` は生のバイトの標準 base64
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LegacyAlcFile {
    /// `tdata` / `tdata_old` / `.` (`dir` の直下、0.5.19〜)
    pub folder: &'static str,
    /// `YYYYMMDD`
    pub date: String,
    pub data: String,
}

/// 在ったが読まなかったファイル (`legacy_alc_files`)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LegacyAlcSkipped {
    pub folder: &'static str,
    pub date: String,
    pub reason: String,
}

/// Windows のログの 1 行 (`windows_log`)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WindowsEvent {
    /// UTC のミリ秒
    pub at_ms: i64,
    pub provider: String,
    pub event_id: u32,
    /// Windows の値のまま (1 = 重大、2 = エラー、3 = 警告、4 = 情報、0 = 指定なし)
    pub level: u8,
    /// 説明の文 (名前・MAC アドレスは伏せてある)。引けなければ記録の値か空
    pub message: String,
}

/// つながっている機械の 1 行 (`usb_ports`)。シリアル番号と機器の ID は入れない
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsbPort {
    /// `COM5`。付いていなければ `None`
    pub port: Option<String>,
    /// 4 桁の 16 進の大文字
    pub vid: Option<String>,
    pub pid: Option<String>,
    /// 機器の ID の `MI_xx` の 2 桁
    pub interface: Option<String>,
    /// Windows の表示名か説明の文 (MAC アドレスは伏せてある)。どちらも無ければ空
    pub name: String,
    /// デバイス マネージャーの問題の番号 (0 = 正常)。状態を取れなければ `None`
    pub problem: Option<u32>,
}

/// 携帯の答え 1 つの、1 秒ぶんのまとめ (`heard`)。16 進はどれも小文字
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhoneAnswer {
    /// 受けたときに出していた値 (16 桁)
    pub value: String,
    /// 値を替えてから 15 秒の間は、その前の値も (前の値への答えかもしれない)
    pub prev_value: Option<String>,
    /// bit7 = 画面オン、bit0-6 = 電池 %
    pub status: u8,
    /// 8 桁
    pub nonce: String,
    /// 24 桁
    pub mac: String,
    pub count: u32,
    /// 中央値 (dBm)
    pub rssi: i32,
    /// 最後に受けた時刻 (この PC の unix ミリ秒)
    pub last_ms: u64,
}

/// 端末の診断。分からなかった物は null
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DiagReport {
    /// 動いているファームの版と、公開中の版
    pub version: Option<String>,
    pub published: Option<String>,
    pub flavor: Option<String>,
    /// NFC が使えるか
    pub nfc: Option<bool>,
    /// 血圧計の登録があるか・血圧計を使う設定か
    pub bp_bonded: Option<bool>,
    pub bp_enabled: Option<bool>,
    /// 記録に残っている、直近の異常な再起動の理由
    pub crash: Option<String>,
    /// 起動の区切りが記録に残っていた。false なら、`crash` が null でも異常な再起動が無かったとは言えない
    pub boot_log: bool,
}

/// つながっている USB の端末。`blinking` は、つなぎ直しを繰り返している (中身が空か、書きかけで起動できない見込み)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FlashSeen {
    pub serial: String,
    pub blinking: bool,
}

/// host → 拡張
// Windows 7 向けの host は idis_* の答えを作らない (`idis_off.rs`)
#[cfg_attr(target_vendor = "win7", allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Out {
    Ready { version: &'static str },
    SdpOffer { viewer_id: String, sdp: String },
    /// カメラ (RTSP は 1 本) の状態
    Camera { ok: bool, message: String },
    /// 見る人ごとの接続の状態。`closed`: host がその人の PeerConnection を畳んだ (切れた・繋がらなかった・離れた)。
    /// 拡張は見る人の一覧から外す (0.4.7〜。cam-room の `peer_left` が来ないまま切れた人を数え続けないため)
    Peer { viewer_id: String, ok: bool, message: String, closed: bool },
    Log { message: String },
    /// 自己更新の状況。`state` は checking / latest / installed / deferred / failed / unsupported (checking 以外で終わり)。
    /// `extension_deferred`: 新しい拡張を見る人が居なくなるまで待たせた (0.4.5〜)。
    /// `extension_on_idle`: その拡張は host が見る人 0 人になったところで自分から入れる (0.4.9〜。拡張は 2 分後の確認し直しをしない)。
    /// `extension_installed`: この確認で拡張のフォルダを入れ替えた (0.4.9〜。拡張は見る人が居ても読み込み直す: force のとき)
    Update {
        state: &'static str,
        current: &'static str,
        latest: Option<String>,
        message: String,
        extension_deferred: bool,
        extension_on_idle: bool,
        extension_installed: bool,
    },
    /// 自己更新で exe を入れ替えたので、見る人が居ない今のうちに終わる (TEARDOWN してから)。
    /// 拡張は待たずに起動し直す (0.4.6〜。古い拡張は知らない type を捨て、port が切れたのを見て起動し直す)
    Restart { message: String },
    /// `idis_list` の答え。`cameras` はカメラ 0〜7 の表示名 (`CH1 構内１` / `CH2`)
    IdisDays { id: String, cameras: Vec<String>, days: Vec<IdisDay> },
    /// `idis_list_day` の答え。`hours[h]` は h 時に録画のあるカメラ (その日に録画が無ければ空の配列)
    IdisHours { id: String, date: String, cameras: Vec<String>, hours: Vec<Vec<u32>> },
    /// 取り出しの途中 (約 1 秒分ごと)。`time` は書いた最後のフレームの時刻
    IdisProgress { id: String, time: String, frames: u64, bytes: u64 },
    /// 取り出しの終わり。`path` は host の PC に置いた MP4。`first`/`last` は実際に入った時間帯
    IdisDone {
        id: String,
        path: String,
        name: String,
        width: u32,
        height: u32,
        first: String,
        last: String,
        frames: u64,
        gaps: u32,
        bytes: u64,
    },
    IdisError { id: String, message: String },
    /// `legacy_alc_read` の答え
    LegacyAlcFiles { id: String, files: Vec<LegacyAlcFile>, skipped: Vec<LegacyAlcSkipped> },
    LegacyAlcError { id: String, message: String },
    /// `legacy_alc_pick` の答え。取り消しは `dir: null`
    LegacyAlcPicked { id: String, dir: Option<String> },
    /// `print_pdf` の答え: プリンターが受けた (IPP の successful-ok 系)。`format` は送った document-format (0.5.25〜。
    /// `application/pdf` か `application/octet-stream (自動判別)`)
    PrintDone { id: String, format: String },
    PrintError { id: String, message: String },
    /// `printer_info` の答え (0.5.27〜)。`model` は `printer-make-and-model` (分からなければ null)、`formats` は
    /// `document-format-supported` (分からなければ空)
    PrinterInfo { id: String, model: Option<String>, formats: Vec<String> },
    /// `diag_device` の答え (0.5.30〜)
    DiagDone { id: String, serial: String, report: DiagReport },
    /// `flash_check` の答え (0.5.30〜)
    FlashDevices { id: String, devices: Vec<FlashSeen> },
    /// `flash_device` の途中経過 (0.5.30〜)。`stage` は `download` / `search` / `write`、`percent` は `write` の間だけ数える
    FlashProgress { id: String, stage: &'static str, percent: u32 },
    /// `flash_device` の答え (0.5.30〜): 書いて照合まで済んだ。`serial` は書いた端末の USB のシリアル番号
    FlashDone { id: String, serial: String },
    /// `devices` は、端末が 2 台以上あって選べなかったときの一覧 (USB のシリアル番号)。ほかの理由では空
    FlashError { id: String, message: String, devices: Vec<String> },
    /// 携帯で点呼 (0.5.28〜): 出している間、1 秒ごとに (答えが無ければ空で)
    Heard { answers: Vec<PhoneAnswer> },
    /// 携帯で点呼のビーコンが出ているか。変わったときだけ
    State { on: bool, message: Option<String> },
    /// `phone_tenko_status` の答え
    PhoneTenkoStatus { id: String, supported: bool, message: Option<String> },
    /// `windows_log_read` の答え (0.5.33〜)。新しい順。`truncated` は、上限で古い方を落としたか、時間切れで古い方を読み切れなかった
    WindowsLog { id: String, events: Vec<WindowsEvent>, truncated: bool },
    WindowsLogError { id: String, message: String },
    /// `usb_ports` の答え (0.5.34〜)
    UsbPorts { id: String, ports: Vec<UsbPort> },
    UsbPortsError { id: String, message: String },
}

/// 1 通読む。stdin が閉じたら `Ok(None)` (= 拡張が閉じた。host は TEARDOWN して終わる)
pub fn read(r: &mut impl Read) -> io::Result<Option<Result<In, String>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_ne_bytes(len) as usize;
    if len > MAX_IN {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "native message too large"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Some(serde_json::from_slice(&buf).map_err(|e| e.to_string())))
}

pub fn write(w: &mut impl Write, msg: &Out) -> io::Result<()> {
    let body = serde_json::to_vec(msg).map_err(io::Error::other)?;
    w.write_all(&(body.len() as u32).to_ne_bytes())?;
    w.write_all(&body)?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(json: &str) -> Vec<u8> {
        let mut v = (json.len() as u32).to_ne_bytes().to_vec();
        v.extend_from_slice(json.as_bytes());
        v
    }

    #[test]
    fn reads_messages_until_eof() {
        let mut data = frame(r#"{"type":"config","rtsp_url":"rtsp://c/s","stun":"s:1"}"#);
        data.extend(frame(r#"{"type":"start"}"#));
        data.extend(frame(r#"{"type":"start","viewer_id":"v1"}"#));
        data.extend(frame(r#"{"type":"sdp_answer","viewer_id":"v2","sdp":"v=0"}"#));
        data.extend(frame(r#"{"type":"update_check"}"#));
        data.extend(frame(r#"{"type":"update_check","chrome":109}"#));
        data.extend(frame(r#"{"type":"pointer","viewer_id":"admin-1","pointer":{"t":"move","x":0.5,"y":0.25}}"#));
        data.extend(frame(r#"{"type":"pointer","pointer":{"t":"hide"}}"#));
        data.extend(frame(r#"{"type":"idis_fetch","id":"f1","cam":0,"from":"2026-12-10 12:00:00","to":"2026-12-10T12:05"}"#));
        data.extend(frame(r#"{"type":"idis_cancel","id":"f1"}"#));
        data.extend(frame(r#"{"type":"idis_list","id":"l1","nvr":{"host":"nvr.local","user":"admin","password":"p"},"names":["構内１"]}"#));
        data.extend(frame(r#"{"type":"legacy_alc_read","id":"q1","dir":"C:\\検知機"}"#));
        data.extend(frame(r#"{"type":"legacy_alc_pick","id":"q2"}"#));
        data.extend(frame(r#"{"type":"print_pdf","id":"p1","printer":"192.0.2.10:631","pdf_base64":"JVBERg==","job_name":"日報"}"#));
        data.extend(frame(r#"{"type":"print_pdf","id":"p2","printer":"192.0.2.10","pdf_base64":"JVBERg==","sides":"two-sided-short-edge"}"#));
        data.extend(frame(r#"{"type":"print_pdf","id":"p3","printer":"192.0.2.10","pdf_base64":"JVBERg==","sides":"two-sided-long-edge"}"#));
        data.extend(frame(r#"{"type":"print_pdf","id":"p4","printer":"192.0.2.10","pdf_base64":"JVBERg==","sides":"duplex"}"#));
        data.extend(frame(r#"{"type":"print_pdf","id":"p5","printer":"192.0.2.10","pdf_base64":"JVBERg==","fit":true}"#));
        data.extend(frame(r#"{"type":"print_pdf","id":"p6","printer":"192.0.2.10","pdf_base64":"JVBERg==","fit":false}"#));
        data.extend(frame(r#"{"type":"print_pdf","id":"p7","printer":"192.0.2.10","pdf_base64":"JVBERg==","fit":"no"}"#));
        data.extend(frame(r#"{"type":"print_pdf","id":"p8","printer":"192.0.2.10","pdf_base64":"JVBERg==","protocol":"ipp"}"#));
        data.extend(frame(r#"{"type":"print_pdf","id":"p9","printer":"192.0.2.10","pdf_base64":"JVBERg==","protocol":"lpr"}"#));
        data.extend(frame(r#"{"type":"print_pdf","id":"p10","printer":"192.0.2.10","pdf_base64":"JVBERg==","protocol":"raw"}"#));
        data.extend(frame(r#"{"type":"printer_info","id":"i1","printer":"192.0.2.10:631"}"#));
        data.extend(frame(r#"{"type":"printer_info","id":"i2"}"#));
        data.extend(frame(r#"{"type":"beacon","value":"0011223344556677","until_ms":1800000000000}"#));
        data.extend(frame(r#"{"type":"phone_tenko_status","id":"s1"}"#));
        data.extend(frame(r#"{"type":"windows_log_read","id":"w1","from_ms":1798538400000,"to_ms":1798542000000}"#));
        data.extend(frame(r#"{"type":"windows_log_read","id":"w2","from_ms":0.5,"to_ms":1}"#));
        data.extend(frame(r#"{"type":"usb_ports","id":"u1"}"#));
        data.extend(frame(r#"{"type":"nope"}"#));
        let mut r = data.as_slice();
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::Config { rtsp_url: "rtsp://c/s".into(), stun: "s:1".into(), name: String::new() })));
        // viewer_id の無い古い拡張は "" (1 人) として読む
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::Start { viewer_id: String::new() })));
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::Start { viewer_id: "v1".into() })));
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::SdpAnswer { viewer_id: "v2".into(), sdp: "v=0".into() })));
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::UpdateCheck { chrome: None })));
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::UpdateCheck { chrome: Some(109) })));
        let pointer = serde_json::json!({"t":"move","x":0.5,"y":0.25});
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::Pointer { viewer_id: "admin-1".into(), pointer })));
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::Pointer { viewer_id: String::new(), pointer: serde_json::json!({"t":"hide"}) })));
        assert_eq!(
            read(&mut r).unwrap(),
            Some(Ok(In::IdisFetch {
                id: "f1".into(),
                cam: 0,
                from: "2026-12-10 12:00:00".into(),
                to: "2026-12-10T12:05".into(),
                nvr: None,
                names: vec![]
            }))
        );
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::IdisCancel { id: "f1".into() })));
        let nvr = IdisNvr { host: "nvr.local".into(), port: None, user: "admin".into(), password: "p".into() };
        assert!(!format!("{nvr:?}").contains("\"p\""), "パスワードを Debug に出さない");
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::IdisList { id: "l1".into(), nvr: Some(nvr), names: vec!["構内１".into()] })));
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::LegacyAlcRead { id: "q1".into(), dir: r"C:\検知機".into() })));
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::LegacyAlcPick { id: "q2".into(), dir: String::new() })));
        assert_eq!(
            read(&mut r).unwrap(),
            Some(Ok(In::PrintPdf {
                id: "p1".into(),
                printer: "192.0.2.10:631".into(),
                pdf_base64: "JVBERg==".into(),
                job_name: "日報".into(),
                sides: Sides::OneSided,
                fit: true,
                protocol: Protocol::Ipp
            }))
        );
        for (id, sides) in [("p2", Sides::TwoSidedShortEdge), ("p3", Sides::TwoSidedLongEdge)] {
            assert_eq!(
                read(&mut r).unwrap(),
                Some(Ok(In::PrintPdf { id: id.into(), printer: "192.0.2.10".into(), pdf_base64: "JVBERg==".into(), job_name: String::new(), sides, fit: true, protocol: Protocol::Ipp }))
            );
        }
        // 知らない sides は読めない (拡張が先に断る)
        assert!(matches!(read(&mut r).unwrap(), Some(Err(_))));
        for (id, fit) in [("p5", true), ("p6", false)] {
            assert_eq!(
                read(&mut r).unwrap(),
                Some(Ok(In::PrintPdf {
                    id: id.into(),
                    printer: "192.0.2.10".into(),
                    pdf_base64: "JVBERg==".into(),
                    job_name: String::new(),
                    sides: Sides::OneSided,
                    fit,
                    protocol: Protocol::Ipp
                }))
            );
        }
        // boolean でない fit は読めない (拡張が先に断る)
        assert!(matches!(read(&mut r).unwrap(), Some(Err(_))));
        // protocol (0.5.26〜): 無ければ ipp、知らない値は読めない (拡張が先に断る)
        for (id, protocol) in [("p8", Protocol::Ipp), ("p9", Protocol::Lpr)] {
            assert_eq!(
                read(&mut r).unwrap(),
                Some(Ok(In::PrintPdf {
                    id: id.into(),
                    printer: "192.0.2.10".into(),
                    pdf_base64: "JVBERg==".into(),
                    job_name: String::new(),
                    sides: Sides::OneSided,
                    fit: true,
                    protocol
                }))
            );
        }
        assert!(matches!(read(&mut r).unwrap(), Some(Err(_))));
        // printer_info (0.5.27〜): printer は必須
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::PrinterInfo { id: "i1".into(), printer: "192.0.2.10:631".into() })));
        assert!(matches!(read(&mut r).unwrap(), Some(Err(_))));
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::Beacon { value: "0011223344556677".into(), until_ms: 1_800_000_000_000 })));
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::PhoneTenkoStatus { id: "s1".into() })));
        // windows_log_read (0.5.33〜): 期間は整数だけ (拡張が先に断る)
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::WindowsLogRead { id: "w1".into(), from_ms: 1_798_538_400_000, to_ms: 1_798_542_000_000 })));
        assert!(matches!(read(&mut r).unwrap(), Some(Err(_))));
        assert_eq!(read(&mut r).unwrap(), Some(Ok(In::UsbPorts { id: "u1".into() })));
        // 知らない type
        assert!(matches!(read(&mut r).unwrap(), Some(Err(_))));
        assert_eq!(read(&mut r).unwrap(), None);
    }

    #[test]
    fn rejects_too_large() {
        let mut data = ((MAX_IN + 1) as u32).to_ne_bytes().to_vec();
        data.extend_from_slice(b"{}");
        assert_eq!(read(&mut data.as_slice()).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn writes_framed_json() {
        let mut out = Vec::new();
        write(&mut out, &Out::SdpOffer { viewer_id: "v1".into(), sdp: "v=0".into() }).unwrap();
        let len = u32::from_ne_bytes(out[..4].try_into().unwrap()) as usize;
        assert_eq!(&out[4..], br#"{"type":"sdp_offer","viewer_id":"v1","sdp":"v=0"}"#);
        assert_eq!(len, out.len() - 4);

        let mut out = Vec::new();
        let m = Out::Update { state: "installed", current: "0.3.0", latest: Some("0.3.1".into()), message: String::new(), extension_deferred: true, extension_on_idle: true, extension_installed: false };
        write(&mut out, &m).unwrap();
        assert_eq!(&out[4..], br#"{"type":"update","state":"installed","current":"0.3.0","latest":"0.3.1","message":"","extension_deferred":true,"extension_on_idle":true,"extension_installed":false}"#);

        let mut out = Vec::new();
        write(&mut out, &Out::Peer { viewer_id: "v1".into(), ok: false, message: "x".into(), closed: true }).unwrap();
        assert_eq!(&out[4..], br#"{"type":"peer","viewer_id":"v1","ok":false,"message":"x","closed":true}"#);

        let mut out = Vec::new();
        let days = vec![IdisDay { date: "2026-12-10".into(), cams: vec![0, 2] }];
        write(&mut out, &Out::IdisDays { id: "l1".into(), cameras: vec!["CH1".into()], days }).unwrap();
        assert_eq!(&out[4..], br#"{"type":"idis_days","id":"l1","cameras":["CH1"],"days":[{"date":"2026-12-10","cams":[0,2]}]}"#);

        let mut out = Vec::new();
        let files = vec![LegacyAlcFile { folder: "tdata", date: "20261219".into(), data: "AAE=".into() }];
        let skipped = vec![LegacyAlcSkipped { folder: "tdata_old", date: "20261218".into(), reason: "x".into() }];
        write(&mut out, &Out::LegacyAlcFiles { id: "q1".into(), files, skipped }).unwrap();
        assert_eq!(
            &out[4..],
            br#"{"type":"legacy_alc_files","id":"q1","files":[{"folder":"tdata","date":"20261219","data":"AAE="}],"skipped":[{"folder":"tdata_old","date":"20261218","reason":"x"}]}"#
        );

        let mut out = Vec::new();
        write(&mut out, &Out::LegacyAlcError { id: "q1".into(), message: "x".into() }).unwrap();
        assert_eq!(&out[4..], br#"{"type":"legacy_alc_error","id":"q1","message":"x"}"#);

        let mut out = Vec::new();
        write(&mut out, &Out::LegacyAlcPicked { id: "q2".into(), dir: None }).unwrap();
        assert_eq!(&out[4..], br#"{"type":"legacy_alc_picked","id":"q2","dir":null}"#);

        let mut out = Vec::new();
        write(&mut out, &Out::PrintDone { id: "p1".into(), format: "application/pdf".into() }).unwrap();
        assert_eq!(&out[4..], br#"{"type":"print_done","id":"p1","format":"application/pdf"}"#);

        let mut out = Vec::new();
        write(&mut out, &Out::PrintError { id: "p1".into(), message: "x".into() }).unwrap();
        assert_eq!(&out[4..], br#"{"type":"print_error","id":"p1","message":"x"}"#);

        let mut out = Vec::new();
        let m = Out::PrinterInfo { id: "i1".into(), model: Some("Canon iR-ADV C3530".into()), formats: vec!["application/pdf".into()] };
        write(&mut out, &m).unwrap();
        assert_eq!(&out[4..], br#"{"type":"printer_info","id":"i1","model":"Canon iR-ADV C3530","formats":["application/pdf"]}"#);

        let mut out = Vec::new();
        write(&mut out, &Out::PrinterInfo { id: "i2".into(), model: None, formats: vec![] }).unwrap();
        assert_eq!(&out[4..], br#"{"type":"printer_info","id":"i2","model":null,"formats":[]}"#);

        let mut out = Vec::new();
        let answers = vec![PhoneAnswer { value: "0a".into(), prev_value: None, status: 194, nonce: "0b".into(), mac: "0c".into(), count: 3, rssi: -51, last_ms: 5 }];
        write(&mut out, &Out::Heard { answers }).unwrap();
        assert_eq!(
            &out[4..],
            br#"{"type":"heard","answers":[{"value":"0a","prev_value":null,"status":194,"nonce":"0b","mac":"0c","count":3,"rssi":-51,"last_ms":5}]}"#
        );

        let mut out = Vec::new();
        write(&mut out, &Out::State { on: true, message: None }).unwrap();
        assert_eq!(&out[4..], br#"{"type":"state","on":true,"message":null}"#);

        let mut out = Vec::new();
        write(&mut out, &Out::PhoneTenkoStatus { id: "s1".into(), supported: false, message: Some("x".into()) }).unwrap();
        assert_eq!(&out[4..], br#"{"type":"phone_tenko_status","id":"s1","supported":false,"message":"x"}"#);

        let mut out = Vec::new();
        let events = vec![WindowsEvent { at_ms: 5, provider: "EventLog".into(), event_id: 6008, level: 2, message: "x".into() }];
        write(&mut out, &Out::WindowsLog { id: "w1".into(), events, truncated: false }).unwrap();
        assert_eq!(
            &out[4..],
            br#"{"type":"windows_log","id":"w1","events":[{"at_ms":5,"provider":"EventLog","event_id":6008,"level":2,"message":"x"}],"truncated":false}"#
        );

        let mut out = Vec::new();
        write(&mut out, &Out::WindowsLogError { id: "w1".into(), message: "x".into() }).unwrap();
        assert_eq!(&out[4..], br#"{"type":"windows_log_error","id":"w1","message":"x"}"#);

        // 取れなかった値は省かずに null
        let mut out = Vec::new();
        let ports = vec![UsbPort { port: Some("COM5".into()), vid: Some("303A".into()), pid: Some("1001".into()), interface: None, name: "x".into(), problem: None }];
        write(&mut out, &Out::UsbPorts { id: "u1".into(), ports }).unwrap();
        assert_eq!(
            &out[4..],
            br#"{"type":"usb_ports","id":"u1","ports":[{"port":"COM5","vid":"303A","pid":"1001","interface":null,"name":"x","problem":null}]}"#
        );

        let mut out = Vec::new();
        write(&mut out, &Out::UsbPortsError { id: "u1".into(), message: "x".into() }).unwrap();
        assert_eq!(&out[4..], br#"{"type":"usb_ports_error","id":"u1","message":"x"}"#);
    }
}
