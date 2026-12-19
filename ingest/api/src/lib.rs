//! ingest (`alc-cam-sd-ingest`) の口の中身。fetch・R2・Secrets Store を持たない部分をここに集め、
//! native のテスト (単体と tests/ の実 DB) で確かめる。直下の Worker は workers-rs に載せるだけ。
//!
//! 1 リクエストの流れ (Worker の `fetch`):
//! 1. [`caller`] — auth-worker が付け直したヘッダから呼び手を決める (管理者のログイン、または運行管理者席の鍵・tenant が UUID)
//! 2. [`parse`] — method・path・本文から [`Op`] を作る。入力の検査と、宛先 (`vpc_binding`) の形の検査 ([`dest`])、
//!    「宛先を書けるのは developer だけ」の検査 (POST の分) はここで終わる (DB に触らない)
//! 3. [`execute`] — カメラの台帳と端末の候補の口を DB で実行する (PATCH の「宛先を変えるか」は今の値と比べる)。
//!    切り出し (`CreateClip` / `GetClip`) は Worker が [`pg`] の関数とカメラ・R2 を組み合わせて行う。
//!    旧検知機の記録 (`PutLegacyAlc` / `ListLegacyAlc`) は Worker が R2 だけで行う (DB に繋がない)
//!
//! 宛先 (`vpc_binding`) は VPC Service の binding 名 (宛先の IP は Cloudflare 側に在り、Worker は持たない)。DB では
//! `cameras.rec_ip` 列に入る ([`pg`])。その binding がこの Worker に在るかは Worker が確かめる ([`Op::vpc_binding`])。
//! 応答・ログに資格情報を出さない。一覧の応答は `vpc_binding` を返すが、パスワードは返さない。
//! 運行管理者席の鍵 ([`Role::TenkoManager`]) に許すのは読み取りと、`POST /legacy-alc` の 1 本だけの書き込み — 一覧 (`GET /cameras`、応答は `id`・`name`・`device_ids` に絞る)、
//! その日のイベント (`GET /events`)・切り出しの再生 (`GET /clips/...`) と、旧アルコール検知機の記録 (`/legacy-alc`)。切り出し・自動切り出しの実行・カメラの編集・
//! 端末の候補・鍵の状態は管理者だけ。
//! カメラの `device_ids` は応答で機体の鍵の ID (`alarm:<fp>`) に畳む (hub の ID は、結び付いた鍵があればその ID。
//! [`pg::fold_device_ids`])。結び付きの無い hub の ID はそのまま返し、管理者向けには `pending_device_ids` にも入れる
//! (機体の鍵への置き換え待ち)。保存 (POST / PATCH) は送られた ID のまま。
//! 拠点 PC の配信の鍵 ([`Role::CamHost`]) に許すのは `GET /cameras/mine` だけで、鍵の端末 (`X-Device-Id`) を
//! 配信担当の順位表 (`cam_stream_devices`) に入れたカメラの RTSP の接続先を、自分の順位 (`rank`、1 = 主) と
//! パスワードを復号して返す (応答に平文が出る口はここだけ)。順位表が空のカメラは `cam_camera_devices` の全員を 1 位とする。

pub mod auto;
pub mod dest;
pub mod pg;

use alc_worker_db::PgClient;
use cam_sd::{jst_compact, jst_date_hour, jst_iso, parse_listing, parse_time, safe_segment, scan_dates};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::dest::VpcBinding;
use crate::pg::{CameraRow, Change, MyCamera, NewCamera, PatchCamera, UpdateOutcome};

/// 端末の候補を集計する日数の既定と上限
pub const DEFAULT_DAYS: i32 = 30;
/// 端末の鍵の状態 (`GET /device-key-status`) の既定の日数 (上限は同じ [`MAX_DAYS`])
pub const DEFAULT_KEY_STATUS_DAYS: i32 = 7;
pub const MAX_DAYS: i32 = 90;
/// 結び付ける端末の数の上限・端末 id の長さの上限
const MAX_DEVICES: usize = 50;
/// 配信担当の端末の数の上限 (migration 189 の priority の CHECK と同じ)
const MAX_STREAM_DEVICES: usize = 10;
const MAX_DEVICE_ID_LEN: usize = 200;
const MAX_NAME_CHARS: usize = 100;
const MAX_USERNAME_CHARS: usize = 100;
const MAX_PASSWORD_CHARS: usize = 200;
const MAX_RTSP_PATH_LEN: usize = 200;
/// RTSP のポートの既定 (migration 188 の DEFAULT と同じ)
pub const DEFAULT_RTSP_PORT: i32 = 554;

/// 利用者に返す失敗。文言は固定の語で、宛先・資格情報・SQL の文を入れない
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub fn body(&self) -> Value {
        json!({ "error": self.message })
    }
}

/// 成功の応答 (status と JSON)
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

/// 呼び手の種類
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// 管理者のログイン (auth-worker の画面用の proxy が付ける `X-User-Role: admin`)。`POST /legacy-alc` のほかの全部の口を使える
    Admin,
    /// 運行管理者席の鍵 (auth-worker の端末用の proxy が付ける `X-Device-Role: device-tenko-manager`)。
    /// 読み取りの口と、旧検知機の記録を置く `POST /legacy-alc` だけを使える ([`tenko_manager_may`])
    TenkoManager,
    /// 拠点 PC の配信の鍵 (auth-worker の端末用の proxy が付ける `X-Device-Role: device-cam-host`)。
    /// 鍵の端末 (`X-Device-Id`) が映すカメラの RTSP の接続先 (`GET /cameras/mine`) だけを使える
    CamHost,
}

/// 運行管理者席の鍵の role (auth-worker `DEVICE_ROLE_TENKO_MANAGER`)
pub const TENKO_MANAGER_DEVICE_ROLE: &str = "device-tenko-manager";
/// 拠点 PC の配信の鍵の role (auth-worker の usage `cam-host`)
pub const CAM_HOST_DEVICE_ROLE: &str = "device-cam-host";

/// auth-worker が付け直したヘッダから決めた呼び手
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub tenant: Uuid,
    /// 開発者の Google ログイン (`X-User-Developer: 1`)。宛先 (`vpc_binding`) を書けるのはこのときだけ (管理者に限る)
    pub developer: bool,
    pub role: Role,
    /// 鍵の端末 (`X-Device-Id`、CoreS3 の鍵の JWT の sub)。[`Role::CamHost`] では必ず `Some`、
    /// [`Role::TenkoManager`] では在れば `Some` (要るのは `POST /legacy-alc` だけで、形もそこで見る)、管理者は `None`
    pub device_id: Option<String>,
}

/// ヘッダから呼び手を決める。`header` は名前で引いて、無ければ `None`。
/// - `X-User-Role: admin` だけ → 管理者。`X-Device-Role: device-tenko-manager` だけ → 運行管理者席。
///   `X-Device-Role: device-cam-host` だけ → 拠点 PC の配信。
///   それ以外 (どちらも無い・他の値・両方ある) → 403。auth-worker はどちらか片方しか付けないので、両方は拒否側に倒す
/// - `X-Tenant-ID` が無い (空を含む) → 401、UUID でない → 400
/// - 拠点 PC の配信は `X-Device-Id` も要る。無い (空を含む) → 401、200 文字を超える → 400
pub fn caller(header: impl Fn(&str) -> Option<String>) -> Result<Caller, ApiError> {
    let role = match (header("X-User-Role"), header("X-Device-Role")) {
        (Some(u), None) if u == "admin" => Role::Admin,
        (None, Some(d)) if d == TENKO_MANAGER_DEVICE_ROLE => Role::TenkoManager,
        (None, Some(d)) if d == CAM_HOST_DEVICE_ROLE => Role::CamHost,
        _ => return Err(ApiError::new(403, "管理者だけが使えます")),
    };
    let tenant = header("X-Tenant-ID")
        .filter(|t| !t.is_empty())
        .ok_or_else(|| ApiError::new(401, "テナントがありません"))?;
    let tenant = Uuid::parse_str(&tenant)
        .map_err(|_| ApiError::new(400, "テナントの形が正しくありません"))?;
    let device_id = if role == Role::CamHost {
        let d = header("X-Device-Id")
            .filter(|d| !d.is_empty())
            .ok_or_else(|| ApiError::new(401, "端末がありません"))?;
        if d.len() > MAX_DEVICE_ID_LEN {
            return Err(ApiError::new(400, "端末の形が正しくありません"));
        }
        Some(d)
    } else if role == Role::TenkoManager {
        header("X-Device-Id").filter(|d| !d.is_empty())
    } else {
        None
    };
    Ok(Caller {
        tenant,
        // 端末の経路で X-User-Developer は付かないが、付いていても席の鍵には宛先を書かせない
        developer: role == Role::Admin && header("X-User-Developer").as_deref() == Some("1"),
        role,
        device_id,
    })
}

/// 口ごとの仕事 (入力は検査済み)
pub enum Op {
    ListCameras,
    /// 拠点 PC の配信の鍵の端末が映すカメラと、その RTSP の接続先 (パスワードは復号して返す)
    MyCameras,
    CreateCamera(CameraInput),
    UpdateCamera(Uuid, CameraPatchInput),
    DeviceCandidates {
        days: i32,
    },
    /// 拠点ごとに「どの鍵で記録が来ているか」(管理者だけ。[`key_status_json`])
    DeviceKeyStatus {
        days: i32,
    },
    CreateClip {
        camera_id: Uuid,
        from_ms: i64,
        to_ms: i64,
    },
    /// R2 のキー (`clips/<tenant>/<camera_id>/<開始>_<終了>.mp4`)。頭のテナントは呼び手のもの
    GetClip {
        key: String,
    },
    /// カメラのその日 (JST) のイベントと切り出し。`[from, to)` は UNIX ms
    Events {
        camera_id: Uuid,
        from_ms: i64,
        to_ms: i64,
    },
    /// 点呼 1 件の本人確認 (指静脈の照合) と、その切り出し (自己点検表 ト①。Refs ippoan/alc-app#720)
    TenkoIdentity {
        session_id: Uuid,
    },
    /// cron と同じ自動切り出しを呼び手のテナントだけで回す。`camera_id` があればその 1 台だけ。
    /// `range` (UNIX ms の `[from, to)`、`date` の JST の 1 日) があれば、直近 24 時間の代わりにその範囲を見る
    AutoRun {
        camera_id: Option<Uuid>,
        range: Option<(i64, i64)>,
    },
    /// 旧アルコール検知機の記録 1 本を R2 に置く。`data` は受けた base64 の文字列のまま
    PutLegacyAlc {
        key: String,
        data: String,
    },
    /// 旧アルコール検知機の記録の、今日を含む 7 日分 ([`legacy_alc_prefix`] の下を [`parse_legacy_alc_key`] で絞る)
    ListLegacyAlc,
}

/// `POST /cameras` の入力 (パスワードは平文のまま。暗号化は [`execute`] が鍵を受けて行う)
pub struct CameraInput {
    name: String,
    vpc_binding: Option<VpcBinding>,
    rec_username: Option<String>,
    rec_password: Option<String>,
    rtsp: RtspInput,
    device_ids: Vec<String>,
    stream_device_ids: Vec<String>,
}

/// RTSP の接続先 (`POST` は省略 = 無し・ポートは 554)
struct RtspInput {
    lan_ip: Option<String>,
    rtsp_port: i32,
    rtsp_path: Option<String>,
}

/// `PATCH /cameras/{id}` の入力 (省略 = 変えない)
pub struct CameraPatchInput {
    name: Change<String>,
    vpc_binding: Change<Option<VpcBinding>>,
    rec_username: Change<Option<String>>,
    rec_password: Change<Option<String>>,
    lan_ip: Change<Option<String>>,
    rtsp_port: Change<i32>,
    rtsp_path: Change<Option<String>>,
    device_ids: Option<Vec<String>>,
    stream_device_ids: Option<Vec<String>>,
}

impl Op {
    /// Secrets Store の鍵 (`SSO_ENCRYPTION_KEY`) が要るか (パスワードを書くときと、拠点 PC へ復号して返すとき)
    pub fn needs_key(&self) -> bool {
        match self {
            Op::MyCameras => true,
            Op::CreateCamera(c) => c.rec_password.is_some(),
            Op::UpdateCamera(_, p) => matches!(p.rec_password, Change::Set(Some(_))),
            _ => false,
        }
    }

    /// 書こうとしている binding 名 (null 化は除く)。Worker はこれが env に在るかを [`execute`] の前に確かめ、
    /// 無ければ 400 にする (この crate は env を持たない)
    pub fn vpc_binding(&self) -> Option<&str> {
        match self {
            Op::CreateCamera(c) => c.vpc_binding.as_ref(),
            Op::UpdateCamera(_, p) => p.vpc_binding.value().and_then(Option::as_ref),
            _ => None,
        }
        .map(VpcBinding::as_str)
    }
}

/// 「キーが在る (null を含む)」と「キーが無い」を分けて読む (`Option<Option<T>>`)
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CameraBody {
    #[serde(default, deserialize_with = "present")]
    name: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    vpc_binding: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    rec_username: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    rec_password: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    lan_ip: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    rtsp_port: Option<Option<i64>>,
    #[serde(default, deserialize_with = "present")]
    rtsp_path: Option<Option<String>>,
    #[serde(default)]
    device_ids: Option<Vec<String>>,
    #[serde(default)]
    stream_device_ids: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ClipBody {
    camera_id: String,
    from: String,
    to: String,
}

#[derive(Deserialize)]
struct AutoRunBody {
    camera_id: Option<String>,
    date: Option<String>,
}

const DATE_FORMAT_MESSAGE: &str = "date は 2026-10-23 の形にしてください (JST の 1 日)";

/// `YYYY-MM-DD` (JST の 1 日) → `[その日 00:00 JST, +24 時間)` の UNIX ms
fn jst_day(d: &str) -> Option<(i64, i64)> {
    if d.len() != 10 {
        return None;
    }
    let from_ms = parse_time(&format!("{d}T00:00:00"))?;
    Some((from_ms, from_ms + 86_400_000))
}

/// `POST /auto-run`。本文は空か `{"camera_id": "<uuid>", "date": "YYYY-MM-DD"}` (どちらも省略・null 可。
/// camera_id 無し = テナントの全カメラ、date 無し = cron と同じ直近 24 時間)
fn auto_run_input(body: &str) -> Result<Op, ApiError> {
    if body.trim().is_empty() {
        return Ok(Op::AutoRun { camera_id: None, range: None });
    }
    let b: AutoRunBody = serde_json::from_str(body)
        .map_err(|_| bad("本文は空か {\"camera_id\": \"...\", \"date\": \"YYYY-MM-DD\"} の JSON にしてください"))?;
    let camera_id = b
        .camera_id
        .map(|v| Uuid::parse_str(&v).map_err(|_| bad("camera_id の形が正しくありません")))
        .transpose()?;
    let range = b
        .date
        .map(|d| jst_day(&d).ok_or_else(|| bad(DATE_FORMAT_MESSAGE)))
        .transpose()?;
    Ok(Op::AutoRun { camera_id, range })
}

/// `POST /auto-run` の `date` が未来の日 (その日の 00:00 JST が今より先) なら 400。[`parse`] は今の時刻を
/// 持たないので、Worker が DB に触る前に呼ぶ
pub fn check_auto_run_range(range: Option<(i64, i64)>, now_ms: i64) -> Result<(), ApiError> {
    match range {
        Some((from_ms, _)) if from_ms > now_ms => Err(bad("date に未来の日は指定できません")),
        _ => Ok(()),
    }
}

fn bad(message: &str) -> ApiError {
    ApiError::new(400, message)
}

fn name_of(v: Option<String>) -> Result<String, ApiError> {
    let n = v.map(|s| s.trim().to_owned()).unwrap_or_default();
    if n.is_empty() || n.chars().count() > MAX_NAME_CHARS {
        return Err(bad("name は 1〜100 文字にしてください"));
    }
    Ok(n)
}

/// 宛先 (VPC Service の binding 名)。null は「取り込まない」
fn vpc_binding_of(v: Option<String>) -> Result<Option<VpcBinding>, ApiError> {
    v.map(|s| VpcBinding::parse(&s).ok_or_else(|| bad("vpc_binding は CAM_ と大文字英数・_ の名前 (64 文字まで) にしてください"))).transpose()
}

/// ユーザー名。null と空は「無し」
fn username_of(v: Option<String>) -> Result<Option<String>, ApiError> {
    let u = v.filter(|s| !s.is_empty());
    if u.as_ref()
        .is_some_and(|s| s.chars().count() > MAX_USERNAME_CHARS || s.contains(':'))
    {
        return Err(bad(
            "rec_username は 100 文字までで、: を含めないでください",
        ));
    }
    Ok(u)
}

fn password_ok(p: &str) -> Result<(), ApiError> {
    if p.chars().count() > MAX_PASSWORD_CHARS {
        return Err(bad("rec_password は 200 文字までにしてください"));
    }
    Ok(())
}

/// 拠点の LAN から見たカメラの IP。null と空は「無し」。プライベートの IPv4 (10/8・172.16/12・192.168/16) だけ
/// (パスワードを返す先なので、LAN の外の宛先を書かせない)
fn lan_ip_of(v: Option<String>) -> Result<Option<String>, ApiError> {
    let Some(s) = v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match s.parse::<std::net::Ipv4Addr>() {
        Ok(ip) if ip.is_private() => Ok(Some(ip.to_string())),
        _ => Err(bad("lan_ip はプライベートの IPv4 (例 192.168.1.64) にしてください")),
    }
}

/// RTSP のポート。null は既定 (554)
fn rtsp_port_of(v: Option<i64>) -> Result<i32, ApiError> {
    match v {
        None => Ok(DEFAULT_RTSP_PORT),
        Some(p) if (1..=65_535).contains(&p) => Ok(p as i32),
        Some(_) => Err(bad("rtsp_port は 1〜65535 にしてください")),
    }
}

/// RTSP のパス (先頭の / は落とす)。null と空は「無し」。URL にそのまま足すので、英数と `/ _ - . ? = &` だけ
fn rtsp_path_of(v: Option<String>) -> Result<Option<String>, ApiError> {
    let Some(p) = v.map(|s| s.trim().trim_start_matches('/').to_owned()).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if p.len() > MAX_RTSP_PATH_LEN
        || !p
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_-.?=&".contains(&b))
        || p.split('/').any(|seg| seg == "..")
    {
        return Err(bad("rtsp_path は 200 文字までの英数と / _ - . ? = & にしてください (例 stream1)"));
    }
    Ok(Some(p))
}

fn change<T, U>(v: Option<Option<T>>, f: impl FnOnce(Option<T>) -> Result<U, ApiError>) -> Result<Change<U>, ApiError> {
    v.map(f).transpose().map(|v| v.map_or(Change::Keep, Change::Set))
}

/// 端末 id の並び (前後の空白を落とし、重複を除いて並べる)
fn device_ids_of(v: Vec<String>) -> Result<Vec<String>, ApiError> {
    let mut ids: Vec<String> = v.into_iter().map(|s| s.trim().to_owned()).collect();
    if ids
        .iter()
        .any(|s| s.is_empty() || s.len() > MAX_DEVICE_ID_LEN)
    {
        return Err(bad("device_ids の要素は 1〜200 文字にしてください"));
    }
    ids.sort();
    ids.dedup();
    if ids.len() > MAX_DEVICES {
        return Err(bad("device_ids は 50 件までにしてください"));
    }
    Ok(ids)
}

/// 配信担当の端末の並び (先頭 = 1 位)。前後の空白を落とす。並びに意味があるので重複は直さず 400
fn stream_device_ids_of(v: Vec<String>) -> Result<Vec<String>, ApiError> {
    let ids: Vec<String> = v.into_iter().map(|s| s.trim().to_owned()).collect();
    if ids
        .iter()
        .any(|s| s.is_empty() || s.len() > MAX_DEVICE_ID_LEN)
    {
        return Err(bad("stream_device_ids の要素は 1〜200 文字にしてください"));
    }
    if ids.len() > MAX_STREAM_DEVICES {
        return Err(bad("stream_device_ids は 10 件までにしてください"));
    }
    if ids.iter().enumerate().any(|(i, id)| ids[..i].contains(id)) {
        return Err(bad("stream_device_ids に同じ端末が 2 回あります"));
    }
    Ok(ids)
}

const BODY_SHAPE: &str = "本文は {\"name\", \"vpc_binding\", \"rec_username\", \"rec_password\", \"lan_ip\", \"rtsp_port\", \"rtsp_path\", \"device_ids\", \"stream_device_ids\"} の JSON にしてください";

fn camera_input(body: &str, caller: &Caller) -> Result<CameraInput, ApiError> {
    let b: CameraBody = serde_json::from_str(body).map_err(|_| bad(BODY_SHAPE))?;
    let vpc_binding = vpc_binding_of(b.vpc_binding.flatten())?;
    if vpc_binding.is_some() && !caller.developer {
        return Err(ApiError::new(
            403,
            "宛先 (vpc_binding) を書けるのはシステム管理者だけです",
        ));
    }
    let rec_password = b.rec_password.flatten().filter(|p| !p.is_empty());
    if let Some(p) = &rec_password {
        password_ok(p)?;
    }
    Ok(CameraInput {
        name: name_of(b.name.flatten())?,
        vpc_binding,
        rec_username: username_of(b.rec_username.flatten())?,
        rec_password,
        rtsp: RtspInput {
            lan_ip: lan_ip_of(b.lan_ip.flatten())?,
            rtsp_port: rtsp_port_of(b.rtsp_port.flatten())?,
            rtsp_path: rtsp_path_of(b.rtsp_path.flatten())?,
        },
        device_ids: device_ids_of(b.device_ids.unwrap_or_default())?,
        stream_device_ids: stream_device_ids_of(b.stream_device_ids.unwrap_or_default())?,
    })
}

fn camera_patch(body: &str) -> Result<CameraPatchInput, ApiError> {
    let b: CameraBody = serde_json::from_str(body).map_err(|_| bad(BODY_SHAPE))?;
    let name = match b.name {
        None => Change::Keep,
        Some(v) => Change::Set(name_of(v)?),
    };
    let vpc_binding = match b.vpc_binding {
        None => Change::Keep,
        Some(v) => Change::Set(vpc_binding_of(v)?),
    };
    let rec_username = match b.rec_username {
        None => Change::Keep,
        Some(v) => Change::Set(username_of(v)?),
    };
    // 省略と "" は変えない、null は消す
    let rec_password = match b.rec_password {
        None => Change::Keep,
        Some(Some(p)) if p.is_empty() => Change::Keep,
        Some(Some(p)) => {
            password_ok(&p)?;
            Change::Set(Some(p))
        }
        Some(None) => Change::Set(None),
    };
    Ok(CameraPatchInput {
        name,
        vpc_binding,
        rec_username,
        rec_password,
        lan_ip: change(b.lan_ip, lan_ip_of)?,
        rtsp_port: change(b.rtsp_port, rtsp_port_of)?,
        rtsp_path: change(b.rtsp_path, rtsp_path_of)?,
        device_ids: b.device_ids.map(device_ids_of).transpose()?,
        stream_device_ids: b.stream_device_ids.map(stream_device_ids_of).transpose()?,
    })
}

fn days_of(query: &str, default: i32) -> Result<i32, ApiError> {
    let raw = query.split('&').find_map(|kv| kv.strip_prefix("days="));
    match raw {
        None => Ok(default),
        Some(v) => v
            .parse::<i32>()
            .ok()
            .filter(|d| (1..=MAX_DAYS).contains(d))
            .ok_or_else(|| bad("days は 1〜90 にしてください")),
    }
}

fn clip_input(body: &str, max_clip_ms: i64) -> Result<Op, ApiError> {
    let b: ClipBody = serde_json::from_str(body).map_err(|_| bad("本文は {\"camera_id\": \"...\", \"from\": \"...\", \"to\": \"...\"} の JSON にしてください"))?;
    let camera_id =
        Uuid::parse_str(&b.camera_id).map_err(|_| bad("camera_id の形が正しくありません"))?;
    let (Some(from_ms), Some(to_ms)) = (parse_time(&b.from), parse_time(&b.to)) else {
        return Err(bad(
            "時刻は 2026-10-23T12:58:00+09:00 の形にしてください (時差が無ければ JST)",
        ));
    };
    if from_ms >= to_ms {
        return Err(bad("to は from より後にしてください"));
    }
    if to_ms - from_ms > max_clip_ms {
        return Err(bad(&format!(
            "一度に切り出せるのは {} 分までです",
            max_clip_ms / 60_000
        )));
    }
    Ok(Op::CreateClip {
        camera_id,
        from_ms,
        to_ms,
    })
}

/// `GET /events?camera_id=<uuid>&date=YYYY-MM-DD` (JST の 1 日)
fn events_input(query: &str) -> Result<Op, ApiError> {
    let get = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(k).and_then(|v| v.strip_prefix('=')));
    let camera_id = get("camera_id")
        .and_then(|v| Uuid::parse_str(v).ok())
        .ok_or_else(|| bad("camera_id の形が正しくありません"))?;
    let (from_ms, to_ms) = get("date").and_then(jst_day).ok_or_else(|| bad(DATE_FORMAT_MESSAGE))?;
    Ok(Op::Events { camera_id, from_ms, to_ms })
}

/// `GET /tenko-identity?session_id=<uuid>`
fn tenko_identity_input(query: &str) -> Result<Op, ApiError> {
    let session_id = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("session_id="))
        .and_then(|v| Uuid::parse_str(v).ok())
        .ok_or_else(|| bad("session_id の形が正しくありません"))?;
    Ok(Op::TenkoIdentity { session_id })
}

/// 点呼の本人確認の行を本人確認 1 件ごとにまとめる (切り出しはカメラごとに並べる。切っていなければ空)
pub fn tenko_identity_json(rows: &[pg::IdentityClip]) -> Value {
    let mut list: Vec<Value> = Vec::new();
    let mut last: Option<Uuid> = None;
    for r in rows {
        if last != Some(r.event_id) {
            list.push(json!({
                "id": r.event_id,
                "phase": r.phase,
                "method": r.method,
                "occurred_at": jst_iso(r.at_ms),
                "device_id": r.device_id,
                "clips": [],
            }));
            last = Some(r.event_id);
        }
        if let (Some(c), Some(item)) = (&r.clip, list.last_mut()) {
            item["clips"].as_array_mut().expect("clips は配列").push(json!({
                "clip_id": c.clip_id,
                "key": c.key,
                "status": c.status,
                "error": c.error,
                "camera_name": r.camera_name,
            }));
        }
    }
    Value::Array(list)
}

/// 手動の切り出しが要求より短い範囲しか取れなかったか (頭が遅い・終わりが早い)。キーフレームに寄って
/// 頭が前に出るのは短縮ではない
pub fn truncated(from_ms: i64, to_ms: i64, actual_from_ms: i64, actual_to_ms: i64) -> bool {
    actual_from_ms > from_ms || actual_to_ms < to_ms
}

/// `GET /clips/<tenant>/<camera_id>/<開始>_<終了>.mp4`。頭が呼び手のテナントでなければ 404
fn clip_key(rest: &str, caller: &Caller) -> Result<String, ApiError> {
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 3 || !parts.iter().all(|p| safe_segment(p)) {
        return Err(ApiError::new(404, "その切り出しはありません"));
    }
    if parts[0] != caller.tenant.to_string() {
        return Err(ApiError::new(404, "その切り出しはありません"));
    }
    Ok(format!("clips/{rest}"))
}

/// 運行管理者席の鍵に許す口: カメラの一覧・その日のイベント・点呼の本人確認・切り出しの再生 (どれも GET の読み取り) と、
/// 旧検知機の記録 (`/legacy-alc`。読むほかに、席の鍵で書ける唯一の口)
fn tenko_manager_may(method: &str, path: &str) -> bool {
    path == "/legacy-alc" && matches!(method, "GET" | "POST")
        || method == "GET" && (path == "/cameras" || path == "/events" || path == "/tenko-identity" || path.starts_with("/clips/"))
}

/// method・path (`PUBLIC_PATH_PREFIX` を剥がした後)・query (`?` の後)・本文から仕事を決める。DB には触らない。
/// 運行管理者席の鍵は [`tenko_manager_may`] の口以外を 403 にする (無い口も 404 でなく 403)
pub fn parse(
    method: &str,
    path: &str,
    query: &str,
    body: &str,
    caller: &Caller,
    max_clip_ms: i64,
) -> Result<Op, ApiError> {
    if caller.role == Role::TenkoManager && !tenko_manager_may(method, path) {
        return Err(ApiError::new(403, "運行管理者席は録画の一覧と再生、旧検知機の記録だけを使えます"));
    }
    if caller.role == Role::CamHost {
        if (method, path) != ("GET", "/cameras/mine") {
            return Err(ApiError::new(403, "拠点 PC の鍵は担当カメラの取得だけを使えます"));
        }
        return Ok(Op::MyCameras);
    }
    match (method, path) {
        ("GET", "/cameras") => Ok(Op::ListCameras),
        ("POST", "/cameras") => Ok(Op::CreateCamera(camera_input(body, caller)?)),
        ("PATCH", p) if p.starts_with("/cameras/") => {
            let id = Uuid::parse_str(&p["/cameras/".len()..])
                .map_err(|_| ApiError::new(404, "そのカメラはありません"))?;
            Ok(Op::UpdateCamera(id, camera_patch(body)?))
        }
        ("GET", "/device-candidates") => Ok(Op::DeviceCandidates {
            days: days_of(query, DEFAULT_DAYS)?,
        }),
        ("GET", "/device-key-status") => Ok(Op::DeviceKeyStatus {
            days: days_of(query, DEFAULT_KEY_STATUS_DAYS)?,
        }),
        ("POST", "/clips") => clip_input(body, max_clip_ms),
        ("POST", "/auto-run") => auto_run_input(body),
        ("GET", "/events") => events_input(query),
        ("GET", "/tenko-identity") => tenko_identity_input(query),
        ("GET", "/legacy-alc") => Ok(Op::ListLegacyAlc),
        ("POST", "/legacy-alc") => legacy_alc_input(body, caller),
        ("GET", p) if p.starts_with("/clips/") => Ok(Op::GetClip {
            key: clip_key(&p["/clips/".len()..], caller)?,
        }),
        _ => Err(ApiError::new(404, "Not Found")),
    }
}

/// 旧検知機の記録 1 本の上限 (base64 を解いた大きさ。host の `legacy_alc.rs` と同じ)
const LEGACY_ALC_MAX_BYTES: usize = 32 * 1024;
/// 旧検知機の記録を返す日数 (JST の今日を含む)
const LEGACY_ALC_DAYS: u32 = 7;

#[derive(Deserialize)]
struct LegacyAlcBody {
    folder: String,
    date: String,
    data: String,
}

/// `POST /legacy-alc`。書けるのは運行管理者席の鍵だけで、置く先は鍵のテナントと端末 (`X-Device-Id`) で決まる
fn legacy_alc_input(body: &str, caller: &Caller) -> Result<Op, ApiError> {
    if caller.role != Role::TenkoManager {
        return Err(ApiError::new(403, "旧検知機の記録を置けるのは運行管理者席だけです"));
    }
    let device_id = caller.device_id.as_deref().ok_or_else(|| ApiError::new(401, "端末がありません"))?;
    // R2 のキーの 1 段に入れるので、段をまたぐ文字を受けない
    if device_id.len() > MAX_DEVICE_ID_LEN || device_id.contains("..") || !device_id.bytes().all(|b| b.is_ascii_graphic() && b != b'/' && b != b'\\') {
        return Err(bad("端末の形が正しくありません"));
    }
    let b: LegacyAlcBody =
        serde_json::from_str(body).map_err(|_| bad("本文は {\"folder\": \"...\", \"date\": \"...\", \"data\": \"...\"} の JSON にしてください"))?;
    if !legacy_alc_folder(&b.folder) {
        return Err(bad("folder は tdata か tdata_old にしてください"));
    }
    if !real_date(&b.date) {
        return Err(bad("date は 20261219 の形の実在する日付にしてください"));
    }
    match base64_len(&b.data) {
        None => return Err(bad("data は標準の base64 にしてください")),
        Some(n) if n > LEGACY_ALC_MAX_BYTES => return Err(bad("data は 32KB までにしてください")),
        Some(_) => {}
    }
    Ok(Op::PutLegacyAlc {
        key: format!("{}{device_id}/{}/{}", legacy_alc_prefix(caller.tenant), b.folder, b.date),
        data: b.data,
    })
}

fn legacy_alc_folder(s: &str) -> bool {
    matches!(s, "tdata" | "tdata_old")
}

/// `YYYYMMDD` で、暦に在る日か (0231 などは日付に直すと別の日になる)
fn real_date(s: &str) -> bool {
    s.len() == 8
        && s.bytes().all(|b| b.is_ascii_digit())
        && jst_day(&format!("{}-{}-{}", &s[..4], &s[4..6], &s[6..])).is_some_and(|(from_ms, _)| jst_date_hour(from_ms).0 == s)
}

/// 標準の base64 (`=` の埋めあり) なら、解いた大きさ。違えば `None`
fn base64_len(s: &str) -> Option<usize> {
    let body = s.strip_suffix("==").or_else(|| s.strip_suffix('=')).unwrap_or(s);
    let ok = s.len().is_multiple_of(4) && body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/');
    ok.then(|| s.len() / 4 * 3 - (s.len() - body.len()))
}

/// テナントの旧検知機の記録の R2 のキーの頭 (この後に `<device_id>/<folder>/<YYYYMMDD>`)。古い分は R2 の lifecycle rule が消す
pub fn legacy_alc_prefix(tenant: Uuid) -> String {
    format!("legacy-alc/{tenant}/")
}

/// 一覧に出すキーか。今日 (JST) を含む 7 日分の形の合うキーなら (device_id, folder, date)
pub fn parse_legacy_alc_key(tenant: Uuid, key: &str, now_ms: i64) -> Option<(String, String, String)> {
    let rest = key.strip_prefix(&legacy_alc_prefix(tenant))?;
    let parts: Vec<&str> = rest.split('/').collect();
    let [device_id, folder, date] = parts[..] else { return None };
    let ok = !device_id.is_empty() && legacy_alc_folder(folder) && scan_dates(now_ms as f64, LEGACY_ALC_DAYS).iter().any(|d| d == date);
    ok.then(|| (device_id.to_owned(), folder.to_owned(), date.to_owned()))
}

/// 切り出しの R2 のキー
pub fn clip_r2_key(tenant: Uuid, camera_id: Uuid, from_ms: i64, to_ms: i64) -> String {
    format!(
        "clips/{tenant}/{camera_id}/{}_{}.mp4",
        jst_compact(from_ms),
        jst_compact(to_ms)
    )
}

/// 元ファイルの R2 のキーの頭 (この後に SD と同じ並びが続く)
pub fn raw_r2_prefix(tenant: Uuid, camera_id: Uuid) -> String {
    format!("{tenant}/{camera_id}")
}

/// SD のルートの一覧 (`sdcard.cgi?action=generate&dir=` の XML) から、いちばん上のフォルダ (カメラ名) を決める。
/// `safe_segment` を満たすフォルダが 1 つだけならそれ、0 か 2 以上なら `None` (呼び手が 502 にする)
pub fn sd_root(listing_xml: &str) -> Option<String> {
    let mut dirs = parse_listing(listing_xml)
        .dirs
        .into_iter()
        .filter(|d| safe_segment(d));
    let root = dirs.next()?;
    dirs.next().is_none().then_some(root)
}

/// Secrets Store の鍵の実値の判定 (worker の `sso_key` が文字列の形と `.get()` の結果の両方に使う)。
/// 無ければ `Err("none")`、空なら `Err("empty")` (ログの種類の語。値・長さは出さない)
pub fn secret_value(v: Option<String>) -> Result<String, &'static str> {
    match v {
        None => Err("none"),
        Some(s) if s.is_empty() => Err("empty"),
        Some(s) => Ok(s),
    }
}

fn camera_json(c: &CameraRow) -> Value {
    json!({
        "id": c.id,
        "name": c.name,
        "vpc_binding": c.vpc_binding,
        "rec_username": c.rec_username,
        "has_password": c.has_password,
        "recording": c.vpc_binding.is_some(),
        "lan_ip": c.lan_ip,
        "rtsp_port": c.rtsp_port,
        "rtsp_path": c.rtsp_path,
        "device_ids": c.device_ids,
        "pending_device_ids": c.pending_device_ids,
        "stream_device_ids": c.stream_device_ids,
        "rec_scanned_until": c.rec_scanned_until_ms.map(jst_iso),
    })
}

/// 端末の鍵の種類 (`GET /device-key-status` の `kind`)。`device_id` は結び付きで畳んだ後の ID。
/// - `machine_key`: `alarm:` で始まる (機体の鍵)
/// - `browser`: `browser`
/// - `hub_unlinked`: 上の 2 つでなく、hub_measurements にだけ出る ID (結び付きが無い = CoreS3 のファーム未更新)
/// - `credential`: それ以外 (自己ペアのキオスクの credential の乱数 ID など)
pub fn key_kind(r: &pg::KeyStatus, device_id: &str) -> &'static str {
    if device_id.starts_with("alarm:") {
        "machine_key"
    } else if device_id == "browser" {
        "browser"
    } else if r.hub_via_key + r.hub_hub_id > 0 && r.measurements == 0 && r.vein_enroll == 0 {
        "hub_unlinked"
    } else {
        "credential"
    }
}

/// `GET /device-key-status` の応答。軸ごとの行 (`rows`、新しい順に整列済み) から端末の行と `unattributed` を組む。
/// `device_id` が無い行 (端末 ID の無い測定) は軸をまたいで合算して `unattributed` に入れる (件数の合計・最終時刻の最大)
pub fn key_status_json(days: i32, rows: &[pg::KeyStatus]) -> Value {
    let devices: Vec<Value> = rows
        .iter()
        .filter_map(|r| {
            let id = r.device_id.as_deref()?;
            Some(json!({
                "device_id": id,
                "kind": key_kind(r, id),
                "counts": {
                    "hub_measurements_via_key": r.hub_via_key,
                    "hub_measurements_hub_id": r.hub_hub_id,
                    "measurements": r.measurements,
                    "vein_enroll": r.vein_enroll,
                    "timecard": r.timecard,
                },
                "last_at": jst_iso(r.last_at_ms),
                "is_dev": r.is_dev,
            }))
        })
        .collect();
    let unattributed = rows.iter().filter(|r| r.device_id.is_none());
    let count: i64 = unattributed.clone().map(|r| r.measurements).sum();
    let last = unattributed.map(|r| r.last_at_ms).max();
    json!({
        "days": days,
        "devices": devices,
        "unattributed": {
            "measurements": count,
            "last_at": last.map(jst_iso),
        },
    })
}

/// 運行管理者席への一覧の 1 件。画面がカメラを引くのに要る項目だけで、録画の設定 (宛先・資格情報・取り込みの進み) は返さない
fn camera_json_for_tenko_manager(c: &CameraRow) -> Value {
    json!({
        "id": c.id,
        "name": c.name,
        "device_ids": c.device_ids,
    })
}

/// 拠点 PC への 1 件 (`rank` = この端末の配信担当の順位、1 = 主)。RTSP は `lan_ip` と `rtsp_path` が両方在るときだけ (無ければ null)。
/// ユーザー名・パスワードは録画用 (`rec_*`) を使い回し、パスワードは復号した平文 (未設定なら null)
fn my_camera_json(c: &MyCamera, key: &str) -> Result<Value, ApiError> {
    let rtsp = match (&c.lan_ip, &c.rtsp_path) {
        (Some(host), Some(path)) => {
            let password = c
                .rec_password_encrypted
                .as_deref()
                .map(|enc| {
                    alc_worker_crypto::secret::decrypt_secret(enc, key)
                        .map_err(|_| ApiError::new(500, "カメラのパスワードを復号できません"))
                })
                .transpose()?;
            json!({
                "host": host,
                "port": c.rtsp_port,
                "path": path,
                "username": c.rec_username,
                "password": password,
            })
        }
        _ => Value::Null,
    };
    Ok(json!({ "id": c.id, "name": c.name, "rank": c.rank, "rtsp": rtsp }))
}

fn db_error(e: &tokio_postgres::Error) -> ApiError {
    if pg::is_vpc_binding_conflict(e) {
        return ApiError::new(409, "その VPC binding は既に使われています");
    }
    ApiError::new(
        500,
        format!("DB の処理に失敗しました ({})", alc_worker_db::kind(e)),
    )
}

fn encrypt(password: Option<String>, key: Option<&str>) -> Result<Option<String>, ApiError> {
    password
        .map(|p| {
            let key = key.ok_or_else(|| ApiError::new(500, "暗号化の鍵がありません"))?;
            alc_worker_crypto::secret::encrypt_secret(&p, key)
                .map_err(|_| ApiError::new(500, "暗号化に失敗しました"))
        })
        .transpose()
}

/// カメラの台帳と端末の候補の口を実行する。`key` は [`Op::needs_key`] のときだけ要る。
/// 切り出しの口 (`CreateClip` / `GetClip`) と旧検知機の記録の口は Worker が行うので、ここに来たら 404
pub async fn execute(
    op: Op,
    caller: &Caller,
    pg: &mut PgClient,
    key: Option<&str>,
) -> Result<Reply, ApiError> {
    let tenant = caller.tenant;
    match op {
        Op::ListCameras => {
            let cameras = pg::list_cameras(pg, tenant, None)
                .await
                .map_err(|e| db_error(&e))?;
            let body = match caller.role {
                Role::Admin => json!({ "can_edit_destination": caller.developer, "cameras": cameras.iter().map(camera_json).collect::<Vec<_>>() }),
                Role::TenkoManager => json!({ "cameras": cameras.iter().map(camera_json_for_tenko_manager).collect::<Vec<_>>() }),
                // parse が通さない
                Role::CamHost => return Err(ApiError::new(403, "拠点 PC の鍵は担当カメラの取得だけを使えます")),
            };
            Ok(Reply { status: 200, body })
        }
        Op::MyCameras => {
            let device = caller
                .device_id
                .clone()
                .ok_or_else(|| ApiError::new(401, "端末がありません"))?;
            let key = key.ok_or_else(|| ApiError::new(500, "暗号化の鍵がありません"))?;
            let cameras = pg::my_cameras(pg, tenant, device)
                .await
                .map_err(|e| db_error(&e))?;
            let list = cameras
                .iter()
                .map(|c| my_camera_json(c, key))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Reply {
                status: 200,
                body: json!({ "cameras": list }),
            })
        }
        Op::CreateCamera(c) => {
            let new = NewCamera {
                name: c.name,
                vpc_binding: c.vpc_binding.map(VpcBinding::into_string),
                rec_username: c.rec_username,
                rec_password_encrypted: encrypt(c.rec_password, key)?,
                lan_ip: c.rtsp.lan_ip,
                rtsp_port: c.rtsp.rtsp_port,
                rtsp_path: c.rtsp.rtsp_path,
                device_ids: c.device_ids,
                stream_device_ids: c.stream_device_ids,
            };
            let row = pg::create_camera(pg, tenant, new)
                .await
                .map_err(|e| db_error(&e))?;
            Ok(Reply {
                status: 201,
                body: camera_json(&row),
            })
        }
        Op::UpdateCamera(id, p) => {
            let rec_password_encrypted = match p.rec_password {
                Change::Keep => Change::Keep,
                Change::Set(v) => Change::Set(encrypt(v, key)?),
            };
            let patch = PatchCamera {
                name: p.name,
                vpc_binding: match p.vpc_binding {
                    Change::Keep => Change::Keep,
                    Change::Set(d) => Change::Set(d.map(VpcBinding::into_string)),
                },
                rec_username: p.rec_username,
                rec_password_encrypted,
                lan_ip: p.lan_ip,
                rtsp_port: p.rtsp_port,
                rtsp_path: p.rtsp_path,
                device_ids: p.device_ids,
                stream_device_ids: p.stream_device_ids,
            };
            match pg::update_camera(pg, tenant, id, patch, caller.developer)
                .await
                .map_err(|e| db_error(&e))?
            {
                UpdateOutcome::Updated(row) => Ok(Reply {
                    status: 200,
                    body: camera_json(&row),
                }),
                UpdateOutcome::NotFound => Err(ApiError::new(404, "そのカメラはありません")),
                UpdateOutcome::Forbidden => Err(ApiError::new(
                    403,
                    "宛先 (vpc_binding) を書けるのはシステム管理者だけです",
                )),
            }
        }
        Op::DeviceCandidates { days } => {
            let rows = pg::device_candidates(pg, tenant, days)
                .await
                .map_err(|e| db_error(&e))?;
            let list: Vec<Value> = rows
                .iter()
                .map(|r| {
                    json!({
                        "device_id": r.device_id,
                        "counts": {
                            "alcohol": r.alcohol,
                            "blood_pressure": r.blood_pressure,
                            "timecard": r.timecard,
                            "license": r.license,
                            "vein_enroll": r.vein_enroll,
                        },
                        "last_at": jst_iso(r.last_at_ms),
                        "is_dev": r.is_dev,
                    })
                })
                .collect();
            Ok(Reply {
                status: 200,
                body: Value::Array(list),
            })
        }
        Op::DeviceKeyStatus { days } => {
            let rows = pg::device_key_status(pg, tenant, days)
                .await
                .map_err(|e| db_error(&e))?;
            Ok(Reply {
                status: 200,
                body: key_status_json(days, &rows),
            })
        }
        Op::Events {
            camera_id,
            from_ms,
            to_ms,
        } => {
            if pg::clip_source(pg, tenant, camera_id)
                .await
                .map_err(|e| db_error(&e))?
                .is_none()
            {
                return Err(ApiError::new(404, "そのカメラはありません"));
            }
            let rows = pg::day_events(pg, tenant, camera_id, from_ms, to_ms)
                .await
                .map_err(|e| db_error(&e))?;
            let list: Vec<Value> = rows
                .iter()
                .map(|r| {
                    json!({
                        "source_table": r.event.source_table,
                        "source_id": r.event.source_id,
                        "kind": r.event.kind,
                        "occurred_at": jst_iso(r.event.at_ms),
                        "device_id": r.event.device_id,
                        "is_dev": r.event.is_dev,
                        "clip": r.clip.as_ref().map(|c| json!({
                            "clip_id": c.clip_id,
                            "key": c.key,
                            "status": c.status,
                            "error": c.error,
                        })),
                    })
                })
                .collect();
            Ok(Reply {
                status: 200,
                body: Value::Array(list),
            })
        }
        Op::TenkoIdentity { session_id } => {
            let rows = pg::tenko_identity(pg, tenant, session_id)
                .await
                .map_err(|e| db_error(&e))?;
            Ok(Reply {
                status: 200,
                body: tenko_identity_json(&rows),
            })
        }
        Op::CreateClip { .. } | Op::GetClip { .. } | Op::AutoRun { .. } | Op::PutLegacyAlc { .. } | Op::ListLegacyAlc => Err(ApiError::new(404, "Not Found")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TENANT: &str = "00000000-0000-4000-8000-000000000001";

    fn headers<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    fn admin(developer: bool) -> Caller {
        Caller {
            tenant: Uuid::parse_str(TENANT).unwrap(),
            developer,
            role: Role::Admin,
            device_id: None,
        }
    }

    fn tenko_manager() -> Caller {
        Caller {
            tenant: Uuid::parse_str(TENANT).unwrap(),
            developer: false,
            role: Role::TenkoManager,
            device_id: None,
        }
    }

    const DEVICE: &str = "alarm:0123456789abcdef";

    fn cam_host() -> Caller {
        Caller {
            tenant: Uuid::parse_str(TENANT).unwrap(),
            developer: false,
            role: Role::CamHost,
            device_id: Some(DEVICE.to_owned()),
        }
    }

    #[test]
    fn tenko_identity_takes_a_session_id() {
        let c = admin(false);
        let sid = "00000000-0000-4000-8000-0000000000cc";
        let Ok(Op::TenkoIdentity { session_id }) = parse("GET", "/tenko-identity", &format!("x=1&session_id={sid}"), "", &c, 1) else {
            panic!("session_id で受ける");
        };
        assert_eq!(session_id.to_string(), sid);
        for q in ["", "session_id=", "session_id=abc"] {
            assert_eq!(status(parse("GET", "/tenko-identity", q, "", &c, 1)), 400, "{q}");
        }
    }

    #[test]
    fn tenko_identity_json_groups_clips_per_identity() {
        let ev = |n: u128, at_ms: i64| (Uuid::from_u128(n), at_ms);
        let clip = |n: u128, key: &str| pg::ClipRef { clip_id: Uuid::from_u128(n), key: key.into(), status: "ready".into(), error: None };
        let (a, at_a) = ev(1, 1_795_000_000_000);
        let (b, at_b) = ev(2, 1_795_000_060_000);
        let row = |id: Uuid, at_ms: i64, phase: &str, clip: Option<pg::ClipRef>, cam: Option<&str>| pg::IdentityClip {
            event_id: id,
            phase: phase.into(),
            method: Some("vein".into()),
            at_ms,
            device_id: Some("alarm:k".into()),
            clip,
            camera_name: cam.map(Into::into),
        };
        let got = tenko_identity_json(&[
            row(a, at_a, "start", Some(clip(10, "clips/x/1.mp4")), Some("入口")),
            row(a, at_a, "start", Some(clip(11, "clips/x/2.mp4")), Some("奥")),
            row(b, at_b, "resume", None, None),
        ]);
        let list = got.as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["phase"], "start");
        assert_eq!(list[0]["method"], "vein");
        assert_eq!(list[0]["occurred_at"], jst_iso(at_a));
        let clips = list[0]["clips"].as_array().unwrap();
        assert_eq!(clips.len(), 2);
        assert_eq!((clips[0]["key"].as_str(), clips[0]["camera_name"].as_str()), (Some("clips/x/1.mp4"), Some("入口")));
        assert_eq!(clips[1]["camera_name"], "奥");
        assert_eq!(list[1]["phase"], "resume");
        assert_eq!(list[1]["clips"], json!([]));
    }

    fn status(r: Result<Op, ApiError>) -> u16 {
        match r {
            Ok(_) => 200,
            Err(e) => e.status,
        }
    }

    #[test]
    fn caller_requires_admin_role() {
        assert_eq!(
            caller(headers(&[("X-Tenant-ID", TENANT)]))
                .unwrap_err()
                .status,
            403
        );
        assert_eq!(
            caller(headers(&[
                ("X-User-Role", "viewer"),
                ("X-Tenant-ID", TENANT)
            ]))
            .unwrap_err()
            .status,
            403
        );
        assert_eq!(
            caller(headers(&[
                ("X-User-Role", "Admin"),
                ("X-Tenant-ID", TENANT)
            ]))
            .unwrap_err()
            .status,
            403
        );
    }

    #[test]
    fn caller_requires_valid_tenant() {
        assert_eq!(
            caller(headers(&[("X-User-Role", "admin")]))
                .unwrap_err()
                .status,
            401
        );
        assert_eq!(
            caller(headers(&[("X-User-Role", "admin"), ("X-Tenant-ID", "")]))
                .unwrap_err()
                .status,
            401
        );
        assert_eq!(
            caller(headers(&[
                ("X-User-Role", "admin"),
                ("X-Tenant-ID", "not-a-uuid")
            ]))
            .unwrap_err()
            .status,
            400
        );
        assert_eq!(
            caller(headers(&[
                ("X-User-Role", "admin"),
                ("X-Tenant-ID", "x' OR 1=1 --")
            ]))
            .unwrap_err()
            .status,
            400
        );
    }

    #[test]
    fn caller_reads_developer_flag() {
        let c = caller(headers(&[
            ("X-User-Role", "admin"),
            ("X-Tenant-ID", TENANT),
        ]))
        .unwrap();
        assert_eq!(c, admin(false));
        let c = caller(headers(&[
            ("X-User-Role", "admin"),
            ("X-Tenant-ID", TENANT),
            ("X-User-Developer", "1"),
        ]))
        .unwrap();
        assert_eq!(c, admin(true));
        let c = caller(headers(&[
            ("X-User-Role", "admin"),
            ("X-Tenant-ID", TENANT),
            ("X-User-Developer", "true"),
        ]))
        .unwrap();
        assert!(!c.developer);
    }

    #[test]
    fn caller_accepts_tenko_manager_device_role() {
        let c = caller(headers(&[
            ("X-Device-Role", "device-tenko-manager"),
            ("X-Tenant-ID", TENANT),
        ]))
        .unwrap();
        assert_eq!(c, tenko_manager());
        // 席の鍵には宛先を書かせない (X-User-Developer が付いていても developer にしない)
        let c = caller(headers(&[
            ("X-Device-Role", "device-tenko-manager"),
            ("X-Tenant-ID", TENANT),
            ("X-User-Developer", "1"),
        ]))
        .unwrap();
        assert_eq!(c, tenko_manager());
        // テナントの検査は管理者と同じ
        assert_eq!(
            caller(headers(&[("X-Device-Role", "device-tenko-manager")]))
                .unwrap_err()
                .status,
            401
        );
        assert_eq!(
            caller(headers(&[
                ("X-Device-Role", "device-tenko-manager"),
                ("X-Tenant-ID", "not-a-uuid")
            ]))
            .unwrap_err()
            .status,
            400
        );
    }

    #[test]
    fn caller_rejects_other_or_ambiguous_roles() {
        for pairs in [
            // 席の鍵以外の端末の鍵
            &[("X-Device-Role", "device-kiosk"), ("X-Tenant-ID", TENANT)][..],
            &[("X-Device-Role", "device-bp-station"), ("X-Tenant-ID", TENANT)][..],
            &[("X-Device-Role", "Device-Tenko-Manager"), ("X-Tenant-ID", TENANT)][..],
            &[("X-Device-Role", ""), ("X-Tenant-ID", TENANT)][..],
            // 両方ある (auth-worker はどちらか片方しか付けない) — 管理者を名乗っても拒否
            &[
                ("X-User-Role", "admin"),
                ("X-Device-Role", "device-tenko-manager"),
                ("X-Tenant-ID", TENANT),
            ][..],
            &[
                ("X-User-Role", "admin"),
                ("X-Device-Role", "device-kiosk"),
                ("X-Tenant-ID", TENANT),
            ][..],
            &[
                ("X-User-Role", "viewer"),
                ("X-Device-Role", "device-tenko-manager"),
                ("X-Tenant-ID", TENANT),
            ][..],
            // 画面のログインの manager は無い (users.role は admin / viewer / payroll)
            &[("X-User-Role", "manager"), ("X-Tenant-ID", TENANT)][..],
        ] {
            assert_eq!(caller(headers(pairs)).unwrap_err().status, 403, "{pairs:?}");
        }
    }

    #[test]
    fn tenko_manager_can_only_read_except_legacy_alc() {
        let m = tenko_manager();
        assert!(matches!(
            parse("GET", "/cameras", "", "", &m, 60_000),
            Ok(Op::ListCameras)
        ));
        let id = "00000000-0000-4000-8000-0000000000aa";
        let clip = format!("/clips/{TENANT}/{id}/20261023T125800_20261023T125930.mp4");
        let patch = format!("/cameras/{id}");
        let events = format!("camera_id={id}&date=2026-10-23");
        assert!(matches!(
            parse("GET", "/events", &events, "", &m, 60_000),
            Ok(Op::Events { .. })
        ));
        // 点呼の本人確認と切り出し (点呼の詳細から見る。Refs ippoan/alc-app#720)
        assert!(matches!(
            parse("GET", "/tenko-identity", &format!("session_id={id}"), "", &m, 60_000),
            Ok(Op::TenkoIdentity { .. })
        ));
        assert!(matches!(
            parse("GET", &clip, "", "", &m, 60_000),
            Ok(Op::GetClip { .. })
        ));
        // 別のテナントの切り出しは管理者と同じく 404
        let other = format!("/clips/00000000-0000-4000-8000-0000000000bb/{id}/20261023T125800_20261023T125930.mp4");
        assert_eq!(status(parse("GET", &other, "", "", &m, 60_000)), 404);
        let clip_body = format!(r#"{{"camera_id":"{id}","from":"2026-10-23T12:58:00","to":"2026-10-23T12:59:00"}}"#);
        for (method, path, query, body) in [
            ("POST", "/cameras", "", r#"{"name":"入口"}"#),
            ("PATCH", patch.as_str(), "", r#"{"name":"入口"}"#),
            ("GET", "/device-candidates", "", ""),
            ("GET", "/device-key-status", "", ""),
            ("POST", "/clips", "", clip_body.as_str()),
            ("POST", "/auto-run", "", ""),
            ("POST", "/events", events.as_str(), ""),
            ("DELETE", "/legacy-alc", "", ""),
            ("GET", "/legacy-alc/", "", ""),
            ("DELETE", clip.as_str(), "", ""),
            ("GET", "/cameras/", "", ""),
            ("GET", patch.as_str(), "", ""),
            ("DELETE", "/cameras", "", ""),
            ("GET", "/nothing", "", ""),
        ] {
            assert_eq!(status(parse(method, path, query, body, &m, 60_000)), 403, "{method} {path}");
        }
        // 管理者は今までどおり (同じ口が通る)
        assert!(matches!(
            parse("GET", "/device-candidates", "", "", &admin(false), 60_000),
            Ok(Op::DeviceCandidates { .. })
        ));
    }

    #[test]
    fn caller_accepts_cam_host_device_role_with_device_id() {
        let c = caller(headers(&[
            ("X-Device-Role", "device-cam-host"),
            ("X-Device-Id", DEVICE),
            ("X-Tenant-ID", TENANT),
        ]))
        .unwrap();
        assert_eq!(c, cam_host());
        // 端末が無い・空 → 401、長すぎ → 400
        for pairs in [
            &[("X-Device-Role", "device-cam-host"), ("X-Tenant-ID", TENANT)][..],
            &[("X-Device-Role", "device-cam-host"), ("X-Device-Id", ""), ("X-Tenant-ID", TENANT)][..],
        ] {
            assert_eq!(caller(headers(pairs)).unwrap_err().status, 401, "{pairs:?}");
        }
        let long = "a".repeat(201);
        assert_eq!(
            caller(headers(&[
                ("X-Device-Role", "device-cam-host"),
                ("X-Device-Id", &long),
                ("X-Tenant-ID", TENANT)
            ]))
            .unwrap_err()
            .status,
            400
        );
        // 管理者と同時は拒否 (X-Device-Id があっても)
        assert_eq!(
            caller(headers(&[
                ("X-User-Role", "admin"),
                ("X-Device-Role", "device-cam-host"),
                ("X-Device-Id", DEVICE),
                ("X-Tenant-ID", TENANT)
            ]))
            .unwrap_err()
            .status,
            403
        );
        // 他の role の X-Device-Id は読まない
        let m = caller(headers(&[
            ("X-Device-Role", "device-tenko-manager"),
            ("X-Device-Id", DEVICE),
            ("X-Tenant-ID", TENANT),
        ]))
        .unwrap();
        assert_eq!(m.device_id, None);
    }

    #[test]
    fn cam_host_can_only_get_its_cameras() {
        let h = cam_host();
        let op = parse("GET", "/cameras/mine", "", "", &h, 60_000).unwrap();
        assert!(matches!(op, Op::MyCameras));
        assert!(op.needs_key());
        let id = "00000000-0000-4000-8000-0000000000aa";
        let patch = format!("/cameras/{id}");
        for (method, path, body) in [
            ("GET", "/cameras", ""),
            ("POST", "/cameras", r#"{"name":"入口"}"#),
            ("PATCH", patch.as_str(), r#"{"name":"入口"}"#),
            ("GET", "/device-candidates", ""),
            ("GET", "/device-key-status", ""),
            ("POST", "/clips", ""),
            ("POST", "/auto-run", ""),
            ("POST", "/cameras/mine", ""),
            ("GET", "/cameras/mine/", ""),
            ("GET", "/nothing", ""),
            ("GET", "/legacy-alc", ""),
            ("POST", "/legacy-alc", r#"{"folder":"tdata","date":"20261219","data":"AAE="}"#),
        ] {
            assert_eq!(status(parse(method, path, "", body, &h, 60_000)), 403, "{method} {path}");
        }
        // 管理者・運行管理者席には無い口
        assert_eq!(status(parse("GET", "/cameras/mine", "", "", &admin(true), 0)), 404);
        assert_eq!(status(parse("GET", "/cameras/mine", "", "", &tenko_manager(), 0)), 403);
    }

    /// 鍵の端末付きの運行管理者席
    fn seat(device_id: &str) -> Caller {
        Caller { device_id: Some(device_id.to_owned()), ..tenko_manager() }
    }

    fn legacy(folder: &str, date: &str, data: &str) -> String {
        json!({ "folder": folder, "date": date, "data": data }).to_string()
    }

    #[test]
    fn caller_reads_device_id_of_tenko_manager() {
        let of = |id: &str| caller(headers(&[("X-Device-Role", "device-tenko-manager"), ("X-Device-Id", id), ("X-Tenant-ID", TENANT)])).unwrap();
        assert_eq!(of(DEVICE), seat(DEVICE));
        // 空は無しと同じ。長すぎても既存の読み取りの口は止めない (POST /legacy-alc が断る)
        assert_eq!(of(""), tenko_manager());
        assert!(matches!(parse("GET", "/cameras", "", "", &of(&"a".repeat(201)), 0), Ok(Op::ListCameras)));
        // 管理者の X-Device-Id は読まない
        let c = caller(headers(&[("X-User-Role", "admin"), ("X-Device-Id", DEVICE), ("X-Tenant-ID", TENANT)])).unwrap();
        assert_eq!(c.device_id, None);
    }

    #[test]
    fn legacy_alc_per_role() {
        let body = legacy("tdata", "20261219", "AAE=");
        let Ok(Op::PutLegacyAlc { key, data }) = parse("POST", "/legacy-alc", "", &body, &seat(DEVICE), 0) else {
            panic!("運行管理者席は置ける");
        };
        assert_eq!(key, format!("legacy-alc/{TENANT}/{DEVICE}/tdata/20261219"));
        assert_eq!(data, "AAE=");
        // 端末の無い席 → 401、管理者・拠点 PC → 403
        assert_eq!(status(parse("POST", "/legacy-alc", "", &body, &tenko_manager(), 0)), 401);
        assert_eq!(status(parse("POST", "/legacy-alc", "", &body, &admin(true), 0)), 403);
        assert_eq!(status(parse("POST", "/legacy-alc", "", &body, &cam_host(), 0)), 403);
        // 読むのは席 (端末が無くてもよい) と管理者。拠点 PC は 403
        for c in [tenko_manager(), seat(DEVICE), admin(false)] {
            assert!(matches!(parse("GET", "/legacy-alc", "", "", &c, 0), Ok(Op::ListLegacyAlc)));
        }
        assert_eq!(status(parse("GET", "/legacy-alc", "", "", &cam_host(), 0)), 403);
    }

    #[test]
    fn legacy_alc_body_is_checked() {
        let post = |body: &str| status(parse("POST", "/legacy-alc", "", body, &seat(DEVICE), 0));
        for folder in ["tdata", "tdata_old"] {
            assert_eq!(post(&legacy(folder, "20280229", "AAEC")), 200);
        }
        for folder in ["", "TDATA", "tdata/", "../tdata", "other"] {
            assert_eq!(post(&legacy(folder, "20261219", "AAE=")), 400, "{folder}");
        }
        for date in ["", "2026121", "202612190", "2026-12-19", "20260229", "20260431", "20261301", "20260100", "2026121a", "+2026121", "２０２６"] {
            assert_eq!(post(&legacy("tdata", date, "AAE=")), 400, "{date}");
        }
        // 空のファイルは通す
        for data in ["", "AA==", "AAE=", "AAEC", "+/+/"] {
            assert_eq!(post(&legacy("tdata", "20261219", data)), 200, "{data}");
        }
        for data in ["A", "AAE", "A===", "====", "=AAA", "AA=A", "-_-_", "AA E", "AAE=\n", "あ"] {
            assert_eq!(post(&legacy("tdata", "20261219", data)), 400, "{data}");
        }
        for body in ["", "[]", "{}", r#"{"folder":"tdata","date":"20261219"}"#, r#"{"folder":"tdata","date":"20261219","data":null}"#] {
            assert_eq!(post(body), 400, "{body}");
        }
    }

    #[test]
    fn legacy_alc_data_is_limited_to_32kb() {
        let post = |data: String| status(parse("POST", "/legacy-alc", "", &legacy("tdata", "20261219", &data), &seat(DEVICE), 0));
        // 32768 バイト = 43692 文字 (埋め 1 つ)。埋めが無ければ 32769 バイト
        assert_eq!(post(format!("{}=", "A".repeat(43_691))), 200);
        assert_eq!(post("A".repeat(43_692)), 400);
        assert_eq!(post("A".repeat(43_696)), 400);
    }

    #[test]
    fn legacy_alc_device_id_stays_in_its_segment() {
        let body = legacy("tdata", "20261219", "AAE=");
        let post = |id: &str| status(parse("POST", "/legacy-alc", "", &body, &seat(id), 0));
        assert_eq!(post("0f0f0f0f-0000-4000-8000-000000000001"), 200);
        assert_eq!(post(&"a".repeat(200)), 200);
        for id in ["a/b", "..", "a..b", "../x", "a\\b", "a b", "a\n", "端末", &"a".repeat(201)] {
            assert_eq!(post(id), 400, "{id}");
        }
    }

    #[test]
    fn legacy_alc_keys_are_listed_for_seven_days() {
        let tenant = Uuid::parse_str(TENANT).unwrap();
        // 2026-03-03 00:30 JST (UTC ではまだ 3/2)
        let now = parse_time("2026-03-03T00:30:00").unwrap();
        let get = |rest: &str| parse_legacy_alc_key(tenant, &format!("legacy-alc/{TENANT}/{rest}"), now);
        assert_eq!(get("alarm:0f/tdata_old/20260303"), Some(("alarm:0f".into(), "tdata_old".into(), "20260303".into())));
        assert!(get("alarm:0f/tdata/20260225").is_some());
        for rest in ["alarm:0f/tdata/20260224", "alarm:0f/tdata/20260304", "alarm:0f/other/20260303", "alarm:0f/tdata", "/tdata/20260303", "a/b/tdata/20260303"] {
            assert_eq!(get(rest), None, "{rest}");
        }
        // 別のテナントのキー
        assert_eq!(parse_legacy_alc_key(tenant, "legacy-alc/00000000-0000-4000-8000-0000000000bb/a/tdata/20260303", now), None);
    }

    #[test]
    fn rtsp_fields_are_checked() {
        let c = admin(false);
        let post = |body: &str| status(parse("POST", "/cameras", "", body, &c, 0));
        assert_eq!(post(r#"{"name":"x","lan_ip":"192.168.1.64","rtsp_port":8554,"rtsp_path":"/stream1"}"#), 200);
        assert_eq!(post(r#"{"name":"x","lan_ip":"10.0.0.5"}"#), 200);
        assert_eq!(post(r#"{"name":"x","lan_ip":"172.16.0.9","rtsp_path":"Streaming/Channels/101"}"#), 200);
        assert_eq!(post(r#"{"name":"x","lan_ip":null,"rtsp_port":null,"rtsp_path":""}"#), 200);
        for body in [
            // LAN の外・形が違う
            r#"{"name":"x","lan_ip":"8.8.8.8"}"#,
            r#"{"name":"x","lan_ip":"127.0.0.1"}"#,
            r#"{"name":"x","lan_ip":"192.168.1.256"}"#,
            r#"{"name":"x","lan_ip":"camera.local"}"#,
            r#"{"name":"x","lan_ip":"fd00::1"}"#,
            // ポート
            r#"{"name":"x","rtsp_port":0}"#,
            r#"{"name":"x","rtsp_port":65536}"#,
            r#"{"name":"x","rtsp_port":"554"}"#,
            // パス (URL を崩す文字・上る)
            r#"{"name":"x","rtsp_path":"a b"}"#,
            r#"{"name":"x","rtsp_path":"x@evil"}"#,
            r#"{"name":"x","rtsp_path":"a#b"}"#,
            r#"{"name":"x","rtsp_path":"../x"}"#,
        ] {
            assert_eq!(post(body), 400, "{body}");
        }
        let long = format!(r#"{{"name":"x","rtsp_path":"{}"}}"#, "a".repeat(201));
        assert_eq!(post(&long), 400);
        // RTSP の項目だけならパスワードの鍵は要らない
        assert!(!parse("POST", "/cameras", "", r#"{"name":"x","lan_ip":"192.168.1.64"}"#, &c, 0).unwrap().needs_key());
    }

    #[test]
    fn rtsp_inputs_are_normalized() {
        assert_eq!(lan_ip_of(Some(" 192.168.1.64 ".into())).unwrap().as_deref(), Some("192.168.1.64"));
        assert_eq!(lan_ip_of(Some("".into())).unwrap(), None);
        assert_eq!(rtsp_port_of(None).unwrap(), 554);
        assert_eq!(rtsp_port_of(Some(8554)).unwrap(), 8554);
        assert_eq!(rtsp_path_of(Some("//stream1".into())).unwrap().as_deref(), Some("stream1"));
        assert_eq!(rtsp_path_of(Some("/".into())).unwrap(), None);
        assert_eq!(rtsp_path_of(Some("live?channel=1&subtype=0".into())).unwrap().as_deref(), Some("live?channel=1&subtype=0"));
    }

    #[test]
    fn my_camera_json_decrypts_only_when_rtsp_is_set() {
        let key = "unit-test-key";
        let enc = alc_worker_crypto::secret::encrypt_secret("p@ss", key).unwrap();
        let cam = MyCamera {
            id: Uuid::parse_str("00000000-0000-4000-8000-0000000000aa").unwrap(),
            name: "入口".to_owned(),
            lan_ip: Some("192.168.1.64".to_owned()),
            rtsp_port: 554,
            rtsp_path: Some("stream1".to_owned()),
            rec_username: Some("viewer".to_owned()),
            rec_password_encrypted: Some(enc.clone()),
            rank: 2,
        };
        assert_eq!(
            my_camera_json(&cam, key).unwrap(),
            json!({
                "id": "00000000-0000-4000-8000-0000000000aa",
                "name": "入口",
                "rank": 2,
                "rtsp": {"host": "192.168.1.64", "port": 554, "path": "stream1", "username": "viewer", "password": "p@ss"},
            })
        );
        // パスワード未設定 → null (他は返す)
        let no_pass = MyCamera { rec_password_encrypted: None, rec_username: None, ..cam.clone() };
        assert_eq!(
            my_camera_json(&no_pass, key).unwrap()["rtsp"],
            json!({"host": "192.168.1.64", "port": 554, "path": "stream1", "username": null, "password": null})
        );
        // lan_ip か rtsp_path が無ければ rtsp: null (鍵が違っても復号しない)
        for c in [MyCamera { lan_ip: None, ..cam.clone() }, MyCamera { rtsp_path: None, ..cam.clone() }] {
            assert_eq!(my_camera_json(&c, "wrong-key").unwrap()["rtsp"], Value::Null);
        }
        // 鍵が違う → 500 (文言に暗号文も平文も入れない)
        let e = my_camera_json(&cam, "wrong-key").unwrap_err();
        assert_eq!(e.status, 500);
        assert!(!e.message.contains(&enc) && !e.message.contains("p@ss"));
    }

    #[test]
    fn auto_run_takes_an_empty_body_or_a_camera_id() {
        let a = admin(false);
        let run = |body: &str| parse("POST", "/auto-run", "", body, &a, 60_000);
        assert!(matches!(run(""), Ok(Op::AutoRun { camera_id: None, range: None })));
        assert!(matches!(run("{}"), Ok(Op::AutoRun { camera_id: None, range: None })));
        assert!(matches!(run(r#"{"date":null}"#), Ok(Op::AutoRun { camera_id: None, range: None })));
        let id = "00000000-0000-4000-8000-0000000000aa";
        let Ok(Op::AutoRun { camera_id: Some(got), range: None }) = run(&format!(r#"{{"camera_id":"{id}"}}"#)) else {
            panic!("camera_id 付きは AutoRun{{Some}} になる");
        };
        assert_eq!(got, Uuid::parse_str(id).unwrap());
        assert_eq!(status(run(r#"{"camera_id":"not-a-uuid"}"#)), 400);
        assert_eq!(status(run("[")), 400);
    }

    #[test]
    fn auto_run_takes_a_jst_date() {
        let a = admin(false);
        let run = |body: &str| parse("POST", "/auto-run", "", body, &a, 60_000);
        // 2026-11-28 00:00 JST = 2026-11-27 15:00 UTC
        let from = 1_795_791_600_000;
        let id = "00000000-0000-4000-8000-0000000000aa";
        let Ok(Op::AutoRun { camera_id: Some(_), range: Some(r) }) = run(&format!(r#"{{"camera_id":"{id}","date":"2026-11-28"}}"#)) else {
            panic!("date 付きは range になる");
        };
        assert_eq!(r, (from, from + 86_400_000));
        assert!(matches!(run(r#"{"date":"2026-11-28"}"#), Ok(Op::AutoRun { camera_id: None, range: Some(_) })));
        for d in [r#""2026-11-28T00:00""#, r#""2026/11/28""#, r#""2026-13-01""#, r#""2026-11-2""#, r#""""#, "20261128"] {
            let e = run(&format!(r#"{{"date":{d}}}"#)).err().unwrap_or_else(|| panic!("{d} は 400"));
            assert_eq!(e.status, 400, "{d}");
        }
        assert_eq!(run(r#"{"date":"2026-11-2x"}"#).err().unwrap().message, "date は 2026-10-23 の形にしてください (JST の 1 日)");
    }

    #[test]
    fn auto_run_rejects_a_future_date() {
        let from = 1_795_791_600_000;
        let day = Some((from, from + 86_400_000));
        assert!(check_auto_run_range(None, 0).is_ok());
        // その日のうち・過ぎた日は通す
        assert!(check_auto_run_range(day, from).is_ok());
        assert!(check_auto_run_range(day, from + 3_600_000).is_ok());
        assert!(check_auto_run_range(day, from + 30 * 86_400_000).is_ok());
        // 前の日のうち (= その日はまだ来ていない) は 400
        let e = check_auto_run_range(day, from - 1).unwrap_err();
        assert_eq!(e.status, 400);
    }

    #[test]
    fn tenko_manager_cannot_auto_run() {
        let m = tenko_manager();
        assert_eq!(status(parse("POST", "/auto-run", "", "", &m, 60_000)), 403);
    }

    #[test]
    fn tenko_manager_camera_json_has_no_recording_settings() {
        let row = CameraRow {
            id: Uuid::parse_str("00000000-0000-4000-8000-0000000000aa").unwrap(),
            name: "入口".to_owned(),
            vpc_binding: Some("CAM_TS_NS320W_55".to_owned()),
            rec_username: Some("viewer".to_owned()),
            has_password: true,
            device_ids: vec!["dev-1".to_owned(), "dev-2".to_owned()],
            pending_device_ids: vec!["dev-1".to_owned()],
            stream_device_ids: vec!["dev-2".to_owned(), "dev-1".to_owned()],
            rec_scanned_until_ms: Some(1_761_191_880_000),
            lan_ip: Some("192.168.1.64".to_owned()),
            rtsp_port: 554,
            rtsp_path: Some("stream1".to_owned()),
        };
        assert_eq!(
            camera_json_for_tenko_manager(&row),
            json!({
                "id": "00000000-0000-4000-8000-0000000000aa",
                "name": "入口",
                "device_ids": ["dev-1", "dev-2"],
            })
        );
        // 管理者の 1 件は今までどおり録画の設定まで返す
        let full = camera_json(&row);
        assert_eq!(full["stream_device_ids"], json!(["dev-2", "dev-1"]));
        assert_eq!(full["device_ids"], json!(["dev-1", "dev-2"]));
        assert_eq!(full["pending_device_ids"], json!(["dev-1"]));
        for k in ["vpc_binding", "rec_username", "has_password", "recording", "rec_scanned_until", "lan_ip", "rtsp_port", "rtsp_path"] {
            assert!(full.get(k).is_some(), "{k}");
        }
    }

    #[test]
    fn camera_device_ids_fold_hub_ids_into_key_ids() {
        let links: std::collections::HashMap<String, String> =
            [("hub-1".to_owned(), "alarm:aaaa".to_owned())].into_iter().collect();
        let ids = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        // hub の ID は結び付いた鍵に畳まれ、鍵が既に在れば 1 つになる (並びは昇順)
        assert_eq!(
            pg::fold_device_ids(&ids(&["hub-1", "alarm:aaaa", "alarm:0001"]), &links),
            (ids(&["alarm:0001", "alarm:aaaa"]), vec![])
        );
        // 結び付きの無い hub の ID はそのまま返り、pending にも入る (alarm: で始まる ID は入らない)
        assert_eq!(
            pg::fold_device_ids(&ids(&["hub-2", "hub-1", "alarm:bbbb"]), &links),
            (ids(&["alarm:aaaa", "alarm:bbbb", "hub-2"]), ids(&["hub-2"]))
        );
        assert_eq!(pg::fold_device_ids(&[], &links), (vec![], vec![]));
    }

    #[test]
    fn writing_vpc_binding_needs_developer() {
        let body = r#"{"name":"入口","vpc_binding":"CAM_TS_NS320W_55"}"#;
        assert_eq!(
            status(parse("POST", "/cameras", "", body, &admin(false), 0)),
            403
        );
        assert_eq!(
            status(parse("POST", "/cameras", "", body, &admin(true), 0)),
            200
        );
        // vpc_binding が null / 無しなら developer でなくても作れる
        assert_eq!(
            status(parse(
                "POST",
                "/cameras",
                "",
                r#"{"name":"入口","vpc_binding":null}"#,
                &admin(false),
                0
            )),
            200
        );
        assert_eq!(
            status(parse(
                "POST",
                "/cameras",
                "",
                r#"{"name":"入口","device_ids":["d1"]}"#,
                &admin(false),
                0
            )),
            200
        );
        // 名前の検査は developer でも通す (IP・小文字は不可。旧い項目名 rec_ip は知らない項目で 400)
        assert_eq!(
            status(parse(
                "POST",
                "/cameras",
                "",
                r#"{"name":"x","vpc_binding":"192.168.1.64"}"#,
                &admin(true),
                0
            )),
            400
        );
        assert_eq!(
            status(parse(
                "POST",
                "/cameras",
                "",
                r#"{"name":"x","vpc_binding":"cam_a"}"#,
                &admin(true),
                0
            )),
            400
        );
        assert_eq!(
            status(parse(
                "POST",
                "/cameras",
                "",
                r#"{"name":"x","rec_ip":"192.168.1.64"}"#,
                &admin(true),
                0
            )),
            400
        );
    }

    #[test]
    fn vpc_binding_to_check_in_env() {
        let dev = admin(true);
        let binding = |method: &str, path: &str, body: &str| {
            parse(method, path, "", body, &dev, 0)
                .unwrap()
                .vpc_binding()
                .map(str::to_owned)
        };
        let path = format!("/cameras/{TENANT}");
        assert_eq!(
            binding("POST", "/cameras", r#"{"name":"x","vpc_binding":"CAM_A"}"#).as_deref(),
            Some("CAM_A")
        );
        assert_eq!(binding("POST", "/cameras", r#"{"name":"x"}"#), None);
        assert_eq!(
            binding("PATCH", &path, r#"{"vpc_binding":"CAM_B"}"#).as_deref(),
            Some("CAM_B")
        );
        // null 化と省略は env を見ない
        assert_eq!(binding("PATCH", &path, r#"{"vpc_binding":null}"#), None);
        assert_eq!(binding("PATCH", &path, r#"{"name":"y"}"#), None);
        assert_eq!(binding("GET", "/cameras", ""), None);
    }

    #[test]
    fn stream_device_ids_keep_order_and_reject_duplicates() {
        let c = admin(false);
        let Ok(Op::CreateCamera(input)) = parse("POST", "/cameras", "", r#"{"name":"x","stream_device_ids":[" alarm:b ","alarm:a"]}"#, &c, 0) else {
            panic!("作成になる");
        };
        // 並びが順位なので並べ替えない (device_ids は並べ替える)
        assert_eq!(input.stream_device_ids, vec!["alarm:b".to_owned(), "alarm:a".to_owned()]);
        let Ok(Op::CreateCamera(none)) = parse("POST", "/cameras", "", r#"{"name":"x"}"#, &c, 0) else {
            panic!("作成になる");
        };
        assert!(none.stream_device_ids.is_empty());
        let id = "/cameras/00000000-0000-4000-8000-0000000000aa";
        let Ok(Op::UpdateCamera(_, keep)) = parse("PATCH", id, "", r#"{"name":"y"}"#, &c, 0) else {
            panic!("編集になる");
        };
        assert_eq!(keep.stream_device_ids, None);
        let Ok(Op::UpdateCamera(_, clear)) = parse("PATCH", id, "", r#"{"stream_device_ids":[]}"#, &c, 0) else {
            panic!("編集になる");
        };
        assert_eq!(clear.stream_device_ids, Some(vec![]));
        for body in [
            r#"{"name":"x","stream_device_ids":["a","a"]}"#,
            r#"{"name":"x","stream_device_ids":["a"," a"]}"#,
            r#"{"name":"x","stream_device_ids":[""]}"#,
            r#"{"name":"x","stream_device_ids":["1","2","3","4","5","6","7","8","9","10","11"]}"#,
            r#"{"name":"x","stream_device_ids":"a"}"#,
        ] {
            assert_eq!(status(parse("POST", "/cameras", "", body, &c, 0)), 400, "{body}");
        }
        let long = format!(r#"{{"stream_device_ids":["{}"]}}"#, "x".repeat(201));
        assert_eq!(status(parse("PATCH", id, "", &long, &c, 0)), 400);
        let ten: Vec<String> = (1..=10).map(|n| format!("d{n}")).collect();
        let body = json!({ "name": "x", "stream_device_ids": ten }).to_string();
        assert!(parse("POST", "/cameras", "", &body, &c, 0).is_ok());
    }

    #[test]
    fn camera_body_is_checked() {
        let c = admin(true);
        assert_eq!(status(parse("POST", "/cameras", "", r#"{}"#, &c, 0)), 400);
        assert_eq!(
            status(parse("POST", "/cameras", "", r#"{"name":"  "}"#, &c, 0)),
            400
        );
        assert_eq!(
            status(parse(
                "POST",
                "/cameras",
                "",
                r#"{"name":"x","extra":1}"#,
                &c,
                0
            )),
            400
        );
        assert_eq!(
            status(parse(
                "POST",
                "/cameras",
                "",
                r#"{"name":"x","rec_username":"a:b"}"#,
                &c,
                0
            )),
            400
        );
        assert_eq!(
            status(parse(
                "POST",
                "/cameras",
                "",
                r#"{"name":"x","device_ids":[""]}"#,
                &c,
                0
            )),
            400
        );
        assert_eq!(
            status(parse("POST", "/cameras", "", "not json", &c, 0)),
            400
        );
        assert_eq!(
            status(parse("PATCH", "/cameras/not-uuid", "", "{}", &c, 0)),
            404
        );
        assert_eq!(
            status(parse(
                "PATCH",
                &format!("/cameras/{TENANT}"),
                "",
                r#"{"name":null}"#,
                &c,
                0
            )),
            400
        );
        assert_eq!(
            status(parse(
                "DELETE",
                &format!("/cameras/{TENANT}"),
                "",
                "",
                &c,
                0
            )),
            404
        );
    }

    #[test]
    fn password_needs_key_only_when_written() {
        let c = admin(false);
        assert!(parse(
            "POST",
            "/cameras",
            "",
            r#"{"name":"x","rec_password":"p"}"#,
            &c,
            0
        )
        .unwrap()
        .needs_key());
        assert!(!parse(
            "POST",
            "/cameras",
            "",
            r#"{"name":"x","rec_password":""}"#,
            &c,
            0
        )
        .unwrap()
        .needs_key());
        let path = format!("/cameras/{TENANT}");
        assert!(parse("PATCH", &path, "", r#"{"rec_password":"p"}"#, &c, 0)
            .unwrap()
            .needs_key());
        assert!(!parse("PATCH", &path, "", r#"{"rec_password":""}"#, &c, 0)
            .unwrap()
            .needs_key());
        assert!(
            !parse("PATCH", &path, "", r#"{"rec_password":null}"#, &c, 0)
                .unwrap()
                .needs_key()
        );
    }

    #[test]
    fn days_are_bounded() {
        let c = admin(false);
        let days = |q: &str| match parse("GET", "/device-candidates", q, "", &c, 0) {
            Ok(Op::DeviceCandidates { days }) => days,
            Ok(_) => unreachable!(),
            Err(e) => -(e.status as i32),
        };
        assert_eq!(days(""), 30);
        assert_eq!(days("days=1"), 1);
        assert_eq!(days("x=1&days=90"), 90);
        assert_eq!(days("days=0"), -400);
        assert_eq!(days("days=91"), -400);
        assert_eq!(days("days=abc"), -400);
    }

    #[test]
    fn key_status_days_default_7_and_bounded() {
        let c = admin(false);
        let days = |q: &str| match parse("GET", "/device-key-status", q, "", &c, 0) {
            Ok(Op::DeviceKeyStatus { days }) => days,
            Ok(_) => unreachable!(),
            Err(e) => -(e.status as i32),
        };
        assert_eq!(days(""), 7);
        assert_eq!(days("days=1"), 1);
        assert_eq!(days("x=1&days=90"), 90);
        assert_eq!(days("days=0"), -400);
        assert_eq!(days("days=91"), -400);
        assert_eq!(days("days=abc"), -400);
        // 候補の口の既定は 30 のまま
        assert!(matches!(
            parse("GET", "/device-candidates", "", "", &c, 0),
            Ok(Op::DeviceCandidates { days: 30 })
        ));
        // 管理者以外 (席の鍵・拠点 PC) は 403。POST は 404
        assert_eq!(status(parse("GET", "/device-key-status", "", "", &tenko_manager(), 0)), 403);
        assert_eq!(status(parse("GET", "/device-key-status", "", "", &cam_host(), 0)), 403);
        assert_eq!(status(parse("POST", "/device-key-status", "", "", &c, 0)), 404);
    }

    #[allow(clippy::too_many_arguments)]
    fn ks(id: Option<&str>, via: i64, hub: i64, m: i64, v: i64, tc: i64, at: i64, dev: bool) -> pg::KeyStatus {
        pg::KeyStatus {
            device_id: id.map(str::to_owned),
            hub_via_key: via,
            hub_hub_id: hub,
            measurements: m,
            vein_enroll: v,
            timecard: tc,
            last_at_ms: at,
            is_dev: dev,
        }
    }

    #[test]
    fn key_kind_is_decided_from_the_folded_id_and_where_it_appears() {
        let k = |r: &pg::KeyStatus| key_kind(r, r.device_id.as_deref().unwrap());
        assert_eq!(k(&ks(Some("alarm:aa"), 0, 0, 1, 0, 0, 0, false)), "machine_key");
        assert_eq!(k(&ks(Some("browser"), 0, 0, 1, 0, 0, 0, false)), "browser");
        // hub_measurements にだけ出る ID = 結び付きの無い hub
        assert_eq!(k(&ks(Some("cores3-x"), 0, 5, 0, 0, 2, 0, false)), "hub_unlinked");
        // 測定や指静脈にも出る ID = credential
        assert_eq!(k(&ks(Some("rand-1"), 0, 0, 3, 0, 0, 0, false)), "credential");
        assert_eq!(k(&ks(Some("rand-2"), 0, 0, 0, 1, 0, 0, false)), "credential");
        assert_eq!(k(&ks(Some("rand-3"), 0, 1, 3, 0, 0, 0, false)), "credential");
    }

    #[test]
    fn key_status_json_assembles_devices_and_unattributed() {
        let rows = [
            ks(Some("alarm:aa"), 2, 3, 4, 1, 1, 1_760_000_000_000, false),
            ks(None, 0, 0, 2, 0, 0, 1_760_000_100_000, false),
            ks(Some("cores3-x"), 0, 5, 0, 0, 2, 1_750_000_000_000, true),
            ks(None, 0, 0, 1, 0, 0, 1_760_000_200_000, true),
        ];
        let v = key_status_json(7, &rows);
        assert_eq!(v["days"], 7);
        let d = v["devices"].as_array().unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!(d[0]["device_id"], "alarm:aa");
        assert_eq!(d[0]["kind"], "machine_key");
        assert_eq!(
            d[0]["counts"],
            json!({"hub_measurements_via_key": 2, "hub_measurements_hub_id": 3, "measurements": 4, "vein_enroll": 1, "timecard": 1})
        );
        assert_eq!(d[0]["last_at"], jst_iso(1_760_000_000_000));
        assert_eq!(d[0]["is_dev"], false);
        assert_eq!(d[1]["kind"], "hub_unlinked");
        assert_eq!(d[1]["is_dev"], true);
        // 端末 ID の無い行は軸をまたいで合算 (件数の合計・最終時刻の最大)
        assert_eq!(v["unattributed"]["measurements"], 3);
        assert_eq!(v["unattributed"]["last_at"], jst_iso(1_760_000_200_000));
        // 無ければ 0 と null
        let none = key_status_json(30, &[]);
        assert_eq!(none["devices"], json!([]));
        assert_eq!(none["unattributed"], json!({"measurements": 0, "last_at": null}));
    }

    #[test]
    fn clip_request_is_checked() {
        let c = admin(false);
        let max = 7_200_000;
        let ok = format!(
            r#"{{"camera_id":"{TENANT}","from":"2026-10-23T12:58:00+09:00","to":"2026-10-23T12:59:30+09:00"}}"#
        );
        match parse("POST", "/clips", "", &ok, &c, max).unwrap() {
            Op::CreateClip { to_ms, from_ms, .. } => assert_eq!(to_ms - from_ms, 90_000),
            _ => unreachable!(),
        }
        // camera_id は必須
        assert_eq!(
            status(parse(
                "POST",
                "/clips",
                "",
                r#"{"from":"2026-10-23T12:58:00","to":"2026-10-23T12:59:00"}"#,
                &c,
                max
            )),
            400
        );
        let bad_id = r#"{"camera_id":"x","from":"2026-10-23T12:58:00","to":"2026-10-23T12:59:00"}"#;
        assert_eq!(status(parse("POST", "/clips", "", bad_id, &c, max)), 400);
        let reversed = format!(
            r#"{{"camera_id":"{TENANT}","from":"2026-10-23T12:59:00","to":"2026-10-23T12:58:00"}}"#
        );
        assert_eq!(status(parse("POST", "/clips", "", &reversed, &c, max)), 400);
        let long = format!(
            r#"{{"camera_id":"{TENANT}","from":"2026-10-23T10:00:00","to":"2026-10-23T12:00:01"}}"#
        );
        assert_eq!(status(parse("POST", "/clips", "", &long, &c, max)), 400);
    }

    #[test]
    fn clip_key_must_be_callers_tenant() {
        let c = admin(false);
        let mine = format!("/clips/{TENANT}/{TENANT}/20261023T125800_20261023T125930.mp4");
        match parse("GET", &mine, "", "", &c, 0).unwrap() {
            Op::GetClip { key } => assert_eq!(
                key,
                format!("clips/{TENANT}/{TENANT}/20261023T125800_20261023T125930.mp4")
            ),
            _ => unreachable!(),
        }
        let other =
            "/clips/00000000-0000-4000-8000-000000000002/x/20261023T125800_20261023T125930.mp4";
        assert_eq!(status(parse("GET", other, "", "", &c, 0)), 404);
        // 旧い形 (clips/<カメラ名>/...) と、パスの細工
        assert_eq!(
            status(parse("GET", "/clips/TS-NS320W-55/a.mp4", "", "", &c, 0)),
            404
        );
        assert_eq!(
            status(parse(
                "GET",
                &format!("/clips/{TENANT}/../x.mp4"),
                "",
                "",
                &c,
                0
            )),
            404
        );
    }

    #[test]
    fn sd_root_needs_exactly_one_folder() {
        let dir = |n: &str| format!(r#"<Dir name="{n}" path="/"></Dir>"#);
        let xml = |dirs: &[&str]| {
            format!(
                "<Root>{}</Root>",
                dirs.iter().map(|d| dir(d)).collect::<String>()
            )
        };
        assert_eq!(
            sd_root(&xml(&["TS-NS320W-55"])),
            Some("TS-NS320W-55".to_owned())
        );
        // 使えない名前は数えない (1 つ残ればそれ)
        assert_eq!(
            sd_root(&xml(&["..", "TS-NS320W-55"])),
            Some("TS-NS320W-55".to_owned())
        );
        assert_eq!(sd_root(&xml(&[])), None);
        assert_eq!(sd_root(&xml(&["a b"])), None);
        assert_eq!(sd_root(&xml(&["CAM-A", "CAM-B"])), None);
        assert_eq!(sd_root(""), None);
    }

    #[test]
    fn keys() {
        let t = Uuid::parse_str(TENANT).unwrap();
        let from = parse_time("2026-10-23T12:58:00+09:00").unwrap();
        let to = parse_time("2026-10-23T12:59:30+09:00").unwrap();
        assert_eq!(
            clip_r2_key(t, t, from, to),
            format!("clips/{TENANT}/{TENANT}/20261023T125800_20261023T125930.mp4")
        );
        assert_eq!(raw_r2_prefix(t, t), format!("{TENANT}/{TENANT}"));
    }

    #[test]
    fn events_query() {
        let c = admin(false);
        let cam = "00000000-0000-4000-8000-0000000000aa";
        let Ok(Op::Events { camera_id, from_ms, to_ms }) = parse("GET", "/events", &format!("camera_id={cam}&date=2026-10-23"), "", &c, 1) else {
            panic!("events");
        };
        assert_eq!(camera_id.to_string(), cam);
        // JST の 0 時から 24 時間
        assert_eq!(from_ms, parse_time("2026-10-22T15:00:00Z").unwrap());
        assert_eq!(to_ms - from_ms, 86_400_000);
        assert_eq!(status(parse("GET", "/events", &format!("date=2026-10-23&camera_id={cam}"), "", &c, 1)), 200);
        for q in [
            "date=2026-10-23".to_owned(),
            format!("camera_id={cam}"),
            "camera_id=x&date=2026-10-23".to_owned(),
            format!("camera_id={cam}&date=2026-1-3"),
            format!("camera_id={cam}&date=2026-10-23T00:00:00"),
            format!("camera_id={cam}&date=2026-13-01"),
            format!("camera_idx={cam}&date=2026-10-23"),
        ] {
            assert_eq!(status(parse("GET", "/events", &q, "", &c, 1)), 400, "{q}");
        }
    }

    #[test]
    fn truncation() {
        // 頭がキーフレームで前に出る・終わりが要求どおり → 短縮ではない
        assert!(!truncated(1000, 2000, 900, 2000));
        assert!(!truncated(1000, 2000, 1000, 2100));
        assert!(truncated(1000, 2000, 1001, 2000));
        assert!(truncated(1000, 2000, 900, 1999));
    }

    #[test]
    fn secret_value_kinds() {
        assert_eq!(secret_value(None), Err("none"));
        assert_eq!(secret_value(Some(String::new())), Err("empty"));
        assert_eq!(secret_value(Some("k".into())), Ok("k".into()));
    }
}
