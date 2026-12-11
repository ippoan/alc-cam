//! IDIS DirectIP（8016 番）のメッセージ層
//!
//! フレーム: "(6" + type(u16 LE) + len(u32 LE) + payload[len]
//! TLV メッセージの payload: 26 バイトの前置き（先頭 4 バイトが 47 91 56 63）+ root オフセット(u32) + TLV 木

use std::io::{Read, Write};

use crate::tlv::{self, Node, TlvError};

pub const MAGIC: [u8; 2] = *b"(6";
pub const PREFIX_TAG: [u8; 4] = [0x47, 0x91, 0x56, 0x63];
const MAX_LEN: usize = 16 * 1024 * 1024;

pub mod t {
    pub const SERVER_HELLO: u16 = 0x14;
    pub const LOGIN: u16 = 0x01;
    pub const LOGIN_REPLY: u16 = 0x03;
    pub const FRAME: u16 = 0xac;
    pub const FRAME_DONE: u16 = 0xad;
}

#[derive(Debug)]
pub enum ProtoError {
    Io(std::io::Error),
    Tlv(TlvError),
    Bad(String),
}

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoError::Io(e) => write!(f, "通信エラー: {e}"),
            ProtoError::Tlv(e) => write!(f, "{e}"),
            ProtoError::Bad(s) => write!(f, "{s}"),
        }
    }
}

impl From<std::io::Error> for ProtoError {
    fn from(e: std::io::Error) -> Self {
        ProtoError::Io(e)
    }
}
impl From<TlvError> for ProtoError {
    fn from(e: TlvError) -> Self {
        ProtoError::Tlv(e)
    }
}

pub struct Msg {
    pub typ: u16,
    /// 8 バイトヘッダ込みの全体（TLV のオフセットはここ基準）
    pub raw: Vec<u8>,
}

impl Msg {
    pub fn payload(&self) -> &[u8] {
        &self.raw[8..]
    }

    /// TLV 木を取り出す（前置きを探して root オフセットを読む）
    pub fn tree(&self) -> Result<Vec<Node>, ProtoError> {
        let p = self.payload();
        let pos = p
            .windows(4)
            .position(|w| w == PREFIX_TAG)
            .ok_or_else(|| ProtoError::Bad(format!("type 0x{:x}: TLV 前置きがない", self.typ)))?;
        let at = 8 + pos + 26;
        let root = self
            .raw
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
            .ok_or_else(|| ProtoError::Bad("root オフセットが範囲外".into()))?;
        Ok(tlv::parse_list(&self.raw, root, 0)?)
    }
}

pub fn frame(typ: u16, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + payload.len());
    v.extend_from_slice(&MAGIC);
    v.extend_from_slice(&typ.to_le_bytes());
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(payload);
    v
}

/// キャプチャした要求をテンプレートにして、木を書き換えて送るためのもの
#[derive(Clone)]
pub struct Template {
    pub typ: u16,
    prefix: Vec<u8>,
    pub tree: Vec<Node>,
}

impl Template {
    pub fn from_raw(raw: &[u8]) -> Result<Self, ProtoError> {
        if raw.len() < 8 + 30 || raw[0..2] != MAGIC {
            return Err(ProtoError::Bad("テンプレートが不正".into()));
        }
        let typ = u16::from_le_bytes([raw[2], raw[3]]);
        let prefix = raw[8..8 + 26].to_vec();
        let root = u32::from_le_bytes([raw[34], raw[35], raw[36], raw[37]]) as usize;
        let tree = tlv::parse_list(raw, root, 0)?;
        Ok(Template { typ, prefix, tree })
    }

    pub fn encode(&self) -> Vec<u8> {
        const ROOT: usize = 8 + 26 + 4;
        let mut body = Vec::new();
        tlv::write_list(&self.tree, ROOT, &mut body);
        let mut payload = Vec::with_capacity(30 + body.len());
        payload.extend_from_slice(&self.prefix);
        payload.extend_from_slice(&(ROOT as u32).to_le_bytes());
        payload.extend_from_slice(&body);
        frame(self.typ, &payload)
    }
}

/// フレーム単位の送受信。`S` は NVR への TCP (host) か、テストの偽物
pub struct Conn<S> {
    s: S,
}

impl<S: Read + Write> Conn<S> {
    pub fn new(s: S) -> Self {
        Conn { s }
    }

    pub fn send_raw(&mut self, b: &[u8]) -> Result<(), ProtoError> {
        self.s.write_all(b)?;
        self.s.flush()?;
        Ok(())
    }

    pub fn recv(&mut self) -> Result<Msg, ProtoError> {
        let mut h = [0u8; 8];
        self.s.read_exact(&mut h)?;
        if h[0..2] != MAGIC {
            return Err(ProtoError::Bad(format!("フレーム先頭が不正: {:02x?}", h)));
        }
        let typ = u16::from_le_bytes([h[2], h[3]]);
        let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
        if len > MAX_LEN {
            return Err(ProtoError::Bad(format!("長さが大きすぎる: {len}")));
        }
        let mut raw = vec![0u8; 8 + len];
        raw[..8].copy_from_slice(&h);
        self.s.read_exact(&mut raw[8..])?;
        Ok(Msg { typ, raw })
    }
}

/// IDIS の日時（年-1970:6 / 月:4 / 日:5 / 時:5 / 分:6 / 秒:6 を詰めた u32）
pub fn pack_time(y: u32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> u32 {
    ((y - 1970) << 26) | (mo << 22) | (d << 17) | (h << 12) | (mi << 6) | s
}

pub fn fmt_time(v: u32) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        (v >> 26) + 1970,
        (v >> 22) & 15,
        (v >> 17) & 31,
        (v >> 12) & 31,
        (v >> 6) & 63,
        v & 63
    )
}

/// 1970-01-01 からの日数（グレゴリオ暦、Howard Hinnant の days_from_civil）
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, m, d)
}

/// IDIS 日時 → 1970 年からの秒（NVR のローカル時刻をそのまま数える）
pub fn to_secs(v: u32) -> i64 {
    let y = i64::from((v >> 26) + 1970);
    let days = days_from_civil(y, i64::from((v >> 22) & 15), i64::from((v >> 17) & 31));
    days * 86_400 + i64::from((v >> 12) & 31) * 3600 + i64::from((v >> 6) & 63) * 60 + i64::from(v & 63)
}

pub fn from_secs(s: i64) -> u32 {
    let (y, m, d) = civil_from_days(s.div_euclid(86_400));
    let r = s.rem_euclid(86_400);
    pack_time(y as u32, m as u32, d as u32, (r / 3600) as u32, (r % 3600 / 60) as u32, (r % 60) as u32)
}

pub fn add_secs(v: u32, s: i64) -> u32 {
    from_secs(to_secs(v) + s)
}

/// 日・時・月の切り出し
pub fn day_start(v: u32) -> u32 {
    v & !((1 << 17) - 1)
}
pub fn month_start(v: u32) -> u32 {
    (v & !((1 << 22) - 1)) | (1 << 17)
}
pub fn hour_of(v: u32) -> usize {
    ((v >> 12) & 31) as usize
}

/// "YYYY-MM-DD" を読む
pub fn parse_date(s: &str) -> Option<u32> {
    parse_time(&format!("{} 00:00:00", s.trim()))
}

/// "YYYY-MM-DD HH:MM:SS" を読む (`T` 区切りと秒なし (`<input type="datetime-local">` の値) も受ける)
pub fn parse_time(s: &str) -> Option<u32> {
    let s = s.trim().replace('T', " ");
    let (date, time) = s.split_once(' ')?;
    let d: Vec<u32> = date.split('-').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    let mut t: Vec<u32> = time.split(':').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    if t.len() == 2 {
        t.push(0);
    }
    if d.len() != 3 || t.len() != 3 {
        return None;
    }
    let ok = (1970..2034).contains(&d[0])
        && (1..=12).contains(&d[1])
        && (1..=31).contains(&d[2])
        && t[0] < 24
        && t[1] < 60
        && t[2] < 60;
    ok.then(|| pack_time(d[0], d[1], d[2], t[0], t[1], t[2]))
}

/// IDIS 独自ヘッダの後ろにある H.264 Annex-B の開始位置
pub fn h264_start(blob: &[u8]) -> Option<usize> {
    // 実データで確認した NAL ヘッダ（AUD/SEI/SPS/PPS/IDR/非 IDR）
    const OK: [u8; 9] = [0x09, 0x67, 0x27, 0x65, 0x25, 0x61, 0x41, 0x21, 0x06];
    blob.windows(5)
        .position(|w| w[..4] == [0, 0, 0, 1] && OK.contains(&w[4]))
}

/// Annex-B を NAL ごとに分割する（開始コードは含めない）
pub fn split_nals(es: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new(); // (開始コードの位置, NAL 本体の位置)
    let mut i = 0;
    while i + 3 <= es.len() {
        if es[i] == 0 && es[i + 1] == 0 {
            if es[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
            if i + 4 <= es.len() && es[i + 2] == 0 && es[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    starts
        .iter()
        .enumerate()
        .map(|(k, &(_, body))| {
            let end = starts.get(k + 1).map_or(es.len(), |&(sc, _)| sc);
            &es[body..end]
        })
        .filter(|n| !n.is_empty())
        .collect()
}

/// Annex-B 内の NAL 種別の一覧
pub fn nal_types(es: &[u8]) -> Vec<u8> {
    split_nals(es).iter().map(|n| n[0] & 0x1f).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_roundtrip() {
        for raw in [
            &include_bytes!("tpl/tpl_ab.bin")[..],
            &include_bytes!("tpl/tpl_b3goto.bin")[..],
            &include_bytes!("tpl/tpl_b3play.bin")[..],
            &include_bytes!("tpl/tpl_af.bin")[..],
        ] {
            let t = Template::from_raw(raw).expect("parse");
            assert_eq!(t.encode(), raw, "再エンコードが元と一致しない");
        }
    }

    #[test]
    fn time_roundtrip() {
        let v = parse_time("2026-12-10 12:00:03").expect("time");
        assert_eq!(v, 3809787907);
        assert_eq!(parse_time("2026-12-10T12:00"), parse_time("2026-12-10 12:00:00"));
        assert_eq!(parse_time("2026-12-10 24:00:00"), None);
        assert_eq!(fmt_time(v), "2026-12-10 12:00:03");
        assert_eq!(from_secs(to_secs(v)), v);
        assert_eq!(fmt_time(add_secs(v, 86_400 * 22)), "2027-01-01 12:00:03");
        assert_eq!(fmt_time(add_secs(v, -3)), "2026-12-10 12:00:00");
        assert_eq!(fmt_time(day_start(v)), "2026-12-10 00:00:00");
        assert_eq!(fmt_time(month_start(v)), "2026-12-01 00:00:00");
        // 1970-01-01 が 0
        assert_eq!(to_secs(pack_time(1970, 1, 1, 0, 0, 0)), 0);
    }

    #[test]
    fn nal_split() {
        let es = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5];
        let n = split_nals(&es);
        assert_eq!(n, vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 5][..]]);
    }
}
