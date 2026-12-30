//! Windows の System ログから、USB・電源・スリープ・起動・ドライバ・ネットワークの行だけを読む (0.5.33〜。Refs ippoan/alc-app#1324)。
//!
//! - 読むだけ。読むログ (System) と送り元 (`PROVIDERS` と名前に usb を含むもの) は固定で、呼び手が選べるのは期間だけ
//! - PC の名前と利用者の欄は返さない。文の中の利用者のフォルダ・PC と利用者の名前・MAC アドレスは伏せる。中身はログ・文言に出さない
//! - 見分けの判定はしない。後で判定できるよう、送り元・番号・時刻はそのまま返す
//!
//! 使うのは Windows 7 の PC なので、Windows 7 向けの host にも入れる。
#![cfg_attr(not(windows), allow(dead_code))]

use crate::native::{self, Out, WindowsEvent};

/// 読む送り元 (このほか、名前に usb を含むもの)。`DNS-Client` は引いた先の名前が入るので読まない
const PROVIDERS: [&str; 12] = [
    "Microsoft-Windows-Kernel-Power",
    "Microsoft-Windows-Power-Troubleshooter",
    "Microsoft-Windows-Kernel-General",
    "Microsoft-Windows-Kernel-PnP",
    "Microsoft-Windows-UserPnp",
    "Microsoft-Windows-DriverFrameworks-UserMode",
    "EventLog",
    SERVICES,
    "Tcpip",
    "Microsoft-Windows-Dhcp-Client",
    "Microsoft-Windows-NDIS",
    "Microsoft-Windows-WLAN-AutoConfig",
];
/// サービス全部の開始・停止を書くので、usb の語がある行だけ返す
const SERVICES: &str = "Service Control Manager";
const MAX_RANGE_MS: i64 = 48 * 3600 * 1000;
/// 9999-12-31T23:59:59.999Z (年が 4 桁に収まる)
const MAX_MS: i64 = 253_402_300_799_999;
/// 絞った後の件数の上限
const MAX_EVENTS: usize = 500;
/// 答えの JSON の上限。Chrome が host から受けるのは 1 通 1MB まで
const MAX_BYTES: usize = 700 * 1024;
const HIDDEN: &str = "***";

/// `windows_log_read` の答え。最大で約 10 秒かかる
pub fn answer(id: String, from_ms: i64, to_ms: i64) -> Out {
    let events = check_range(from_ms, to_ms).and_then(|()| {
        let names = ["COMPUTERNAME", "USERNAME"].iter().filter_map(|k| std::env::var(k).ok()).collect();
        let mut found = Found { from_ms, to_ms, names, events: Vec::new(), truncated: false };
        read(&mut found).map(|()| found)
    });
    match events {
        Ok(found) => fit(id, found.events, found.truncated),
        Err(message) => Out::WindowsLogError { id, message },
    }
}

fn check_range(from_ms: i64, to_ms: i64) -> Result<(), String> {
    if from_ms < 0 || to_ms > MAX_MS || from_ms >= to_ms {
        return Err("期間の指定が違います".into());
    }
    if to_ms - from_ms > MAX_RANGE_MS {
        return Err("期間は 48 時間までで指定してください".into());
    }
    Ok(())
}

/// 答えの JSON が `MAX_BYTES` に収まるまで、古い方を落とす (`events` は新しい順)
fn fit(id: String, mut events: Vec<WindowsEvent>, mut truncated: bool) -> Out {
    let mut size = Vec::new();
    // Vec への書き込みと、文字列と整数だけの JSON 化は失敗しない
    let _ = native::write(&mut size, &Out::WindowsLog { id: id.clone(), events: vec![], truncated });
    let mut total = size.len();
    let keep = events
        .iter()
        .take_while(|e| {
            // 1 は区切りのカンマ
            total += serde_json::to_vec(e).map_or(MAX_BYTES, |v| v.len()) + 1;
            total <= MAX_BYTES
        })
        .count();
    truncated |= keep < events.len();
    events.truncate(keep);
    Out::WindowsLog { id, events, truncated }
}

/// 期間の中の行だけを返す XPath。整数から組んだ時刻しか入らない
fn query(from_ms: i64, to_ms: i64) -> String {
    format!("*[System[TimeCreated[@SystemTime>='{}' and @SystemTime<='{}']]]", utc(from_ms), utc(to_ms))
}

/// 読みながら絞ったもの (新しい順)
struct Found {
    from_ms: i64,
    to_ms: i64,
    /// 文の中で伏せる名前
    names: Vec<String>,
    events: Vec<WindowsEvent>,
    truncated: bool,
}

impl Found {
    /// 1 件ぶんの XML を見て、返す種類なら足す。`describe` は送り元の名前から説明の文を引く (取れなければ `None`)。
    /// 件数の上限を超えたら `false` (もう読まなくてよい)
    fn add(&mut self, xml: &str, describe: impl FnOnce(&str) -> Option<String>) -> bool {
        let Some(r) = parse(xml) else { return true };
        if !(self.from_ms..=self.to_ms).contains(&r.at_ms) || !wanted(&r.provider) {
            return true;
        }
        // 日付の前後などに入る、見えない向きの印は除く
        let text = describe(&r.provider).unwrap_or_default().replace(['\u{200e}', '\u{200f}'], "");
        if r.provider == SERVICES && !has_usb(&text) && !has_usb(&r.data) {
            return true;
        }
        if self.events.len() == MAX_EVENTS {
            self.truncated = true;
            return false;
        }
        let message = if r.provider == "EventLog" && r.event_id == 6011 {
            // PC の名前を変えた記録。前の名前は伏せようが無い
            String::new()
        } else {
            let text = if text.trim().is_empty() { &r.data } else { &text };
            // 環境変数の PC の名前は 15 文字で切れているので、行に書いてある名前も伏せる
            let pc = r.computer.split('.').next().unwrap_or_default();
            hide(text.trim(), self.names.iter().map(String::as_str).chain([pc]))
        };
        self.events.push(WindowsEvent { at_ms: r.at_ms, provider: r.provider, event_id: r.event_id, level: r.level, message });
        true
    }
}

fn wanted(provider: &str) -> bool {
    PROVIDERS.contains(&provider) || has_usb(provider)
}

fn has_usb(s: &str) -> bool {
    s.to_ascii_lowercase().contains("usb")
}

// ---- XML (EvtRender が作る形だけ) ----

#[derive(Debug, Default, PartialEq)]
struct Record {
    at_ms: i64,
    provider: String,
    event_id: u32,
    level: u8,
    /// 伏せるためだけに読む
    computer: String,
    /// EventData・UserData の値 (`名前=値` を `, ` でつなぐ)
    data: String,
}

fn parse(xml: &str) -> Option<Record> {
    let mut r = Record::default();
    let (mut at, mut event_id) = (None, None);
    let mut data: Vec<String> = Vec::new();
    let mut in_data = false;
    // 直前に開いたタグ (名前, 中身)。すぐ閉じたら、間の文字が値
    let mut open: Option<(&str, &str)> = None;
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        let text = &rest[..lt];
        let gt = lt + rest[lt..].find('>')?;
        let tag = &rest[lt + 1..gt];
        rest = &rest[gt + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            if let Some((_, tag)) = open.take().filter(|(n, _)| *n == name) {
                let value = unescape(text);
                match name {
                    _ if in_data => data.extend(labeled(name, attr(tag, "Name"), value.trim())),
                    "EventID" => event_id = value.trim().parse().ok(),
                    "Level" => r.level = value.trim().parse().unwrap_or(0),
                    "Computer" => r.computer = value,
                    _ => {}
                }
            }
            if matches!(name, "EventData" | "UserData") {
                in_data = false;
            }
            continue;
        }
        let name = tag.split([' ', '\t', '\r', '\n', '/']).next().unwrap_or_default();
        open = (!tag.ends_with('/')).then_some((name, tag));
        match name {
            _ if in_data => {}
            "Provider" => r.provider = attr(tag, "Name")?,
            "TimeCreated" => at = attr(tag, "SystemTime").and_then(|t| parse_utc(&t)),
            "EventData" | "UserData" => in_data = open.is_some(),
            _ => {}
        }
    }
    r.at_ms = at?;
    r.event_id = event_id?;
    r.data = data.join(", ");
    Some(r)
}

/// EventData の値 1 つ。空・バイト列 (伏せ字が効かない)・利用者や PC の名前の欄は入れない
fn labeled(tag: &str, name: Option<String>, value: &str) -> Option<String> {
    if value.is_empty() || tag == "Binary" {
        return None;
    }
    let name = name.or_else(|| (tag != "Data").then(|| tag.to_string()));
    let Some(name) = name else { return Some(value.to_string()) };
    let n = name.to_ascii_lowercase();
    let private = n == "user" || n.ends_with("sid") || ["username", "computer", "machinename", "hostname"].iter().any(|p| n.contains(p));
    (!private).then(|| format!("{name}={value}"))
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let (_, v) = tag.split_once(&format!(" {name}="))?;
    let quote = v.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    v[1..].split_once(quote).map(|(v, _)| unescape(v))
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let c = rest.find(';').and_then(|end| {
            let c = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                e => {
                    let n = e.strip_prefix('#')?;
                    char::from_u32(n.strip_prefix(['x', 'X']).map_or_else(|| n.parse(), |h| u32::from_str_radix(h, 16)).ok()?)?
                }
            };
            Some((c, end + 1))
        });
        let (c, len) = c.unwrap_or(('&', 1));
        out.push(c);
        rest = &rest[len..];
    }
    out + rest
}

// ---- 時刻 ----

/// `2026-12-29T10:56:01.123456700Z` → UTC のミリ秒
fn parse_utc(s: &str) -> Option<i64> {
    let n = |r: std::ops::Range<usize>| s.get(r).filter(|p| p.bytes().all(|b| b.is_ascii_digit()))?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let secs = n(11..13)? * 3600 + n(14..16)? * 60 + n(17..19)?;
    let frac: String = s.get(19..)?.strip_prefix('.').unwrap_or_default().chars().take_while(char::is_ascii_digit).chain("000".chars()).take(3).collect();
    // 1970-01-01 からの日数 (3 月始まりの年で数える)
    let (y, m) = if m > 2 { (y, m - 3) } else { (y - 1, m + 9) };
    let days = y * 365 + y / 4 - y / 100 + y / 400 + (m * 153 + 2) / 5 + d - 1 - 719_468;
    Some((days * 86_400 + secs) * 1000 + frac.parse::<i64>().ok()?)
}

/// UTC のミリ秒 (0 以上) → `2026-12-29T10:56:01.123Z`
fn utc(ms: i64) -> String {
    let (days, t) = (ms / 86_400_000 + 719_468, ms % 86_400_000);
    let (era, doe) = (days / 146_097, days % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", t / 3_600_000, t / 60_000 % 60, t / 1000 % 60, t % 1000)
}

// ---- 伏せ字 ----

fn hide<'a>(text: &str, names: impl Iterator<Item = &'a str>) -> String {
    let text = names.filter(|n| !n.trim().is_empty()).fold(hide_user_folders(text), |t, n| hide_name(&t, n.trim()));
    hide_macs(&text)
}

/// `…\Users\<名前>` の名前。続きが無い (名前で終わる) ときはどこまでが名前か分からないので、その行の終わりまで伏せる
fn hide_user_folders(text: &str) -> String {
    const USERS: &str = r"\users\";
    // ASCII だけ小文字にするので、位置は元の文と同じ
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(i) = lower[at..].find(USERS) {
        let start = at + i + USERS.len();
        out.push_str(&text[at..start]);
        at = start + text[start..].find(['\\', '/', '"', '<', '>', '|', ':', '*', '?', '\r', '\n']).unwrap_or(text.len() - start);
        if at > start {
            out.push_str(HIDDEN);
        }
    }
    out + &text[at..]
}

/// 名前そのもの (大文字小文字は問わない)。英数字で始まる・終わる名前は、ほかの語の一部なら伏せない
fn hide_name(text: &str, name: &str) -> String {
    let same = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut before = None;
    while let Some(c) = rest.chars().next() {
        let mut after = rest.chars();
        let hit = name.chars().all(|n| after.next().is_some_and(|c| same(c, n)))
            && !(word(before) && word(name.chars().next()))
            && !(word(name.chars().last()) && word(after.clone().next()));
        if hit {
            out.push_str(HIDDEN);
            rest = after.as_str();
            before = name.chars().last();
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
            before = Some(c);
        }
    }
    out
}

/// `00-11-22-33-44-55`・`00:11:…`・`001122334455`・`0x001122334455` (DHCP の文)
pub(crate) fn hide_macs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let len = word_len(rest);
        if len == 0 {
            let c = rest.chars().next().map_or(1, char::len_utf8);
            out.push_str(&rest[..c]);
            rest = &rest[c..];
            continue;
        }
        let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
        let word = &rest[..len];
        let bare = word.strip_prefix("0x").or_else(|| word.strip_prefix("0X")).unwrap_or(word);
        // 2 桁ずつ同じ記号でつながっている所の終わり
        let (mut end, mut pairs) = (len, usize::from(len == 2 && hex(word)));
        let sep = rest[len..].chars().next().filter(|c| matches!(c, '-' | ':'));
        while let (true, Some(sep)) = (pairs > 0, sep) {
            let Some(next) = rest[end..].strip_prefix(sep) else { break };
            if word_len(next) != 2 || !hex(&next[..2]) {
                break;
            }
            end += 3;
            pairs += 1;
        }
        if pairs >= 6 || (bare.len() == 12 && hex(bare)) {
            out.push_str(HIDDEN);
        } else {
            out.push_str(&rest[..end]);
        }
        rest = &rest[end..];
    }
    out
}

/// 頭から続く英数字の長さ
fn word_len(s: &str) -> usize {
    s.bytes().take_while(u8::is_ascii_alphanumeric).count()
}

// ---- 読む ----

#[cfg(not(windows))]
fn read(_: &mut Found) -> Result<(), String> {
    Err("Windows のログは Windows でだけ読めます".into())
}

#[cfg(windows)]
use win::read;

#[cfg(windows)]
mod win {
    use std::collections::HashMap;
    use std::ptr::null;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        GetLastError, BOOL, ERROR_EVT_MAX_INSERTS_REACHED, ERROR_EVT_UNRESOLVED_PARAMETER_INSERT, ERROR_EVT_UNRESOLVED_VALUE_INSERT,
        ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, ERROR_TIMEOUT,
    };
    use windows_sys::Win32::System::EventLog::{
        EvtClose, EvtFormatMessage, EvtFormatMessageEvent, EvtNext, EvtOpenPublisherMetadata, EvtQuery, EvtQueryChannelPath, EvtQueryReverseDirection,
        EvtRender, EvtRenderEventXml, EVT_HANDLE,
    };

    use super::{query, Found};

    /// 読むのにかける時間。拡張は 20 秒待つ
    const MAX_TIME: Duration = Duration::from_secs(10);
    /// 1 回に受ける件数
    const BATCH: usize = 10;

    /// 0 でないハンドル。手放すと閉じる
    struct Handle(EVT_HANDLE);

    impl Handle {
        fn new(h: EVT_HANDLE) -> Option<Handle> {
            (h != 0).then_some(Handle(h))
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: 自分だけが持つ、まだ閉じていないハンドル
            unsafe { EvtClose(self.0) };
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn last_error() -> u32 {
        // SAFETY: 引数の無い、このスレッドのエラー番号を返すだけの関数
        unsafe { GetLastError() }
    }

    /// 新しい順に読んで `found` へ。時間切れなら読めた所までで `truncated`
    pub fn read(found: &mut Found) -> Result<(), String> {
        let until = Instant::now() + MAX_TIME;
        let (path, xpath) = (wide("System"), wide(&query(found.from_ms, found.to_ms)));
        // SAFETY: どちらも 0 で終わる UTF-16 で、呼び出しの間は生きている
        let result = unsafe { EvtQuery(0, path.as_ptr(), xpath.as_ptr(), EvtQueryChannelPath | EvtQueryReverseDirection) };
        let result = Handle::new(result).ok_or_else(|| format!("Windows のログを開けません (エラー {})", last_error()))?;
        let mut buf = vec![0u16; 4096];
        let mut publishers: HashMap<String, Option<Handle>> = HashMap::new();
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                found.truncated = true;
                return Ok(());
            }
            let mut raw: [EVT_HANDLE; BATCH] = [0; BATCH];
            let mut count = 0u32;
            // SAFETY: raw は BATCH 件ぶんの書き込み先で、count に入れた数だけ埋まる
            if unsafe { EvtNext(result.0, BATCH as u32, raw.as_mut_ptr(), left.as_millis() as u32, 0, &mut count) } == 0 {
                match last_error() {
                    ERROR_NO_MORE_ITEMS => {}
                    ERROR_TIMEOUT => found.truncated = true,
                    e => return Err(format!("Windows のログを読めません (エラー {e})")),
                }
                return Ok(());
            }
            // 途中で抜けても全部閉じるよう、先に受け取る
            let events: Vec<Handle> = raw.into_iter().take(count as usize).filter_map(Handle::new).collect();
            for event in &events {
                let Some(xml) = render(event, &mut buf) else { continue };
                let more = found.add(&xml, |provider| {
                    let publisher = publishers.entry(provider.to_string()).or_insert_with(|| open_publisher(provider));
                    describe(publisher.as_ref()?, event, &mut buf)
                });
                if !more {
                    return Ok(());
                }
            }
        }
    }

    /// 送り元の説明の文の表。入っていない送り元なら `None`
    fn open_publisher(provider: &str) -> Option<Handle> {
        let name = wide(provider);
        // SAFETY: name は 0 で終わる UTF-16。ほかは「この PC・既定の言語」
        Handle::new(unsafe { EvtOpenPublisherMetadata(0, name.as_ptr(), null(), 0, 0) })
    }

    fn render(event: &Handle, buf: &mut Vec<u16>) -> Option<String> {
        text(buf, |b| {
            let (mut used, mut count) = (0u32, 0u32);
            // SAFETY: b の長さ (バイト) を渡していて、それを超えて書かれない
            let ok = unsafe { EvtRender(0, event.0, EvtRenderEventXml, (b.len() * 2) as u32, b.as_mut_ptr().cast(), &mut used, &mut count) };
            (ok, (used as usize).div_ceil(2))
        })
    }

    fn describe(publisher: &Handle, event: &Handle, buf: &mut Vec<u16>) -> Option<String> {
        text(buf, |b| {
            let mut used = 0u32;
            // SAFETY: b の長さ (文字) を渡していて、それを超えて書かれない。値の配列は使わない (0 件)
            let ok = unsafe { EvtFormatMessage(publisher.0, event.0, 0, 0, null(), EvtFormatMessageEvent, b.len() as u32, b.as_mut_ptr(), &mut used) };
            (ok, used as usize)
        })
    }

    /// 足りなければ `buf` を広げて 1 度だけやり直す。`call` は (成否, 要る・使った長さ) を返す
    fn text(buf: &mut Vec<u16>, call: impl Fn(&mut [u16]) -> (BOOL, usize)) -> Option<String> {
        for _ in 0..2 {
            let (ok, used) = call(buf);
            match if ok != 0 { 0 } else { last_error() } {
                ERROR_INSUFFICIENT_BUFFER => buf.resize(used.max(buf.len()), 0),
                // 差し込む値が足りないだけなら、文は入っている
                0 | ERROR_EVT_UNRESOLVED_VALUE_INSERT | ERROR_EVT_UNRESOLVED_PARAMETER_INSERT | ERROR_EVT_MAX_INSERTS_REACHED => {
                    let written = &buf[..used.min(buf.len())];
                    let end = written.iter().position(|&c| c == 0).unwrap_or(written.len());
                    return Some(String::from_utf16_lossy(&written[..end]));
                }
                _ => return None,
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-29T10:56:01Z
    const AT: i64 = 1_798_541_761_000;

    fn found() -> Found {
        Found { from_ms: AT - 3_600_000, to_ms: AT + 3_600_000, names: vec!["SEKI-PC".into(), "tenko".into()], events: vec![], truncated: false }
    }

    fn xml(provider: &str, id: u32, time: &str, data: &str) -> String {
        format!(
            "<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'><System><Provider Name='{provider}'/><EventID>{id}</EventID><Level>4</Level><TimeCreated SystemTime='{time}'/><Computer>SEKI-PC</Computer></System><EventData>{data}</EventData></Event>"
        )
    }

    fn one(provider: &str, id: u32, data: &str, message: Option<&str>) -> Option<WindowsEvent> {
        let mut f = found();
        assert!(f.add(&xml(provider, id, "2026-12-29T10:56:01.000000000Z", data), |_| message.map(str::to_string)));
        f.events.pop()
    }

    /// Windows 7 の形 (EventID に Qualifiers、名前の無い Data、Binary)
    const WIN7: &str = "<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'><System><Provider Name='EventLog'/><EventID Qualifiers='32768'>6008</EventID><Level>2</Level><Task>0</Task><Keywords>0x80000000000000</Keywords><TimeCreated SystemTime='2026-12-29T10:56:01.000000000Z'/><EventRecordID>12345</EventRecordID><Channel>System</Channel><Computer>SEKI-PC</Computer><Security/></System><EventData><Data>19:56:01</Data><Data>2026/12/29</Data><Data></Data><Binary>EA070C00</Binary></EventData></Event>";

    /// Windows 10 の形 (Guid・Version・Correlation、名前のある Data)
    const WIN10: &str = "<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'><System><Provider Name='Microsoft-Windows-Kernel-Power' Guid='{331c3b3a-2005-44c2-ac5e-77220c37d6b4}'/><EventID>42</EventID><Version>3</Version><Level>4</Level><Task>64</Task><Opcode>0</Opcode><Keywords>0x8000000000000404</Keywords><TimeCreated SystemTime='2026-12-29T10:56:01.1234567Z'/><EventRecordID>9</EventRecordID><Correlation/><Execution ProcessID='4' ThreadID='8'/><Channel>System</Channel><Computer>seki-pc.example.local</Computer><Security UserID='S-1-5-18'/></System><EventData><Data Name='TargetState'>4</Data><Data Name='Reason'>A &amp; B &#60;x&#x3e;</Data><Data Name='Empty'/></EventData></Event>";

    #[test]
    fn parses_windows_7_and_10() {
        let r = parse(WIN7).unwrap();
        assert_eq!((r.provider.as_str(), r.event_id, r.level, r.at_ms), ("EventLog", 6008, 2, AT));
        assert_eq!((r.computer.as_str(), r.data.as_str()), ("SEKI-PC", "19:56:01, 2026/12/29"));
        let r = parse(WIN10).unwrap();
        assert_eq!((r.provider.as_str(), r.event_id, r.level, r.at_ms), ("Microsoft-Windows-Kernel-Power", 42, 4, AT + 123));
        assert_eq!(r.data, "TargetState=4, Reason=A & B <x>");
        for broken in ["", "<Event>", "<Event", "<Event><System><Provider Name='EventLog'/></System></Event>"] {
            assert_eq!(parse(broken), None, "{broken}");
        }
    }

    #[test]
    fn user_data_does_not_replace_the_header() {
        let data = "<UserData><InstallDeviceID xmlns='x'><DriverName>usbser.inf</DriverName><EventID>1</EventID><Computer>x</Computer></InstallDeviceID></UserData>";
        let r = parse(&xml("Microsoft-Windows-UserPnp", 20001, "2026-12-29T10:56:01Z", "").replace("<EventData></EventData>", data)).unwrap();
        assert_eq!((r.event_id, r.computer.as_str()), (20001, "SEKI-PC"));
        assert_eq!(r.data, "DriverName=usbser.inf, EventID=1");
    }

    #[test]
    fn times_round_trip() {
        for (ms, s) in [
            (0, "1970-01-01T00:00:00.000Z"),
            (AT + 123, "2026-12-29T10:56:01.123Z"),
            (951_782_400_000, "2000-02-29T00:00:00.000Z"),
            (1_835_395_199_999, "2028-02-28T23:59:59.999Z"),
            (MAX_MS, "9999-12-31T23:59:59.999Z"),
        ] {
            assert_eq!((utc(ms).as_str(), parse_utc(s)), (s, Some(ms)));
        }
        assert_eq!(parse_utc("2026-12-29T10:56:01.5Z"), Some(AT + 500));
        assert_eq!(parse_utc("2026/12"), None);
        assert_eq!(query(0, AT), "*[System[TimeCreated[@SystemTime>='1970-01-01T00:00:00.000Z' and @SystemTime<='2026-12-29T10:56:01.000Z']]]");
    }

    #[test]
    fn checks_the_range() {
        assert!(check_range(AT, AT + MAX_RANGE_MS).is_ok());
        for (from, to) in [(AT, AT + MAX_RANGE_MS + 1), (AT, AT), (AT, AT - 1), (-1, 1), (i64::MIN, i64::MAX), (MAX_MS, MAX_MS + 1)] {
            let Out::WindowsLogError { id, .. } = answer("w1".into(), from, to) else { panic!("{from} {to}") };
            assert_eq!(id, "w1");
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn only_on_windows() {
        let Out::WindowsLogError { message, .. } = answer("w1".into(), AT - 1, AT) else { panic!() };
        assert!(message.contains("Windows でだけ"));
    }

    #[test]
    fn keeps_only_the_fixed_providers() {
        for p in PROVIDERS.into_iter().filter(|p| *p != SERVICES).chain(["Microsoft-Windows-USB-USBHUB3", "usbser"]) {
            assert_eq!(one(p, 1, "", Some("x")).unwrap().provider, p);
        }
        for p in ["Microsoft-Windows-DNS-Client", "Microsoft-Windows-Kernel-Processor-Power", "User32", "Microsoft-Windows-Winlogon"] {
            assert_eq!(one(p, 1, "", Some("usb")), None);
        }
        // サービスは usb の語がある行だけ
        assert_eq!(one(SERVICES, 7036, "<Data>Windows Update</Data>", Some("Windows Update サービスは停止しました")), None);
        assert!(one(SERVICES, 7026, "", Some("次のドライバーを読み込めませんでした: USBSER")).is_some());
        assert!(one(SERVICES, 7000, "<Data>usbser</Data>", None).is_some());
    }

    #[test]
    fn keeps_events_without_a_description() {
        let e = one("Microsoft-Windows-Kernel-Power", 41, "<Data Name='BugcheckCode'>0</Data>", None).unwrap();
        assert_eq!((e.event_id, e.message.as_str()), (41, "BugcheckCode=0"));
        assert_eq!(one("usbhub", 9, "", None).unwrap().message, "");
        // 利用者・PC の名前の欄とバイト列は、説明の文が無くても返さない
        let data = "<Data Name='UserName'>a</Data><Data Name='UserSid'>b</Data><Data Name='ComputerName'>c</Data><Data Name='Port'>3</Data><Binary>00</Binary>";
        assert_eq!(one("usbhub", 9, data, None).unwrap().message, "Port=3");
    }

    #[test]
    fn drops_events_outside_the_range() {
        let mut f = found();
        for time in ["2026-12-29T09:56:00.999Z", "2026-12-29T11:56:01.001Z"] {
            assert!(f.add(&xml("EventLog", 1, time, ""), |_| None));
        }
        assert!(f.events.is_empty());
    }

    #[test]
    fn hides_names_and_addresses() {
        let h = |s: &str| hide(s, ["SEKI-PC", "tenko", "", "山田"].into_iter());
        for (text, want) in [
            (r"\??\C:\Users\Taro Yamada\ntuser.dat を読みました", r"\??\C:\Users\***\ntuser.dat を読みました"),
            (r"\Device\HarddiskVolume2\USERS\taro\a と c:\users\jiro\b", r"\Device\HarddiskVolume2\USERS\***\a と c:\users\***\b"),
            ("C:\\Users\\taro が\r\n次", "C:\\Users\\***\r\n次"),
            ("seki-pc.example.local の Tenkoさん", "***.example.local の ***さん"),
            // ほかの語の一部は伏せない
            ("tenko2 stenko", "tenko2 stenko"),
            ("担当山田太郎", "担当***太郎"),
            ("アドレス 00-11-22-aa-BB-cc と 00:11:22:aa:bb:cc。", "アドレス *** と ***。"),
            ("ネットワーク アドレス 0x001122AABBCC のカード", "ネットワーク アドレス *** のカード"),
            (r"HWAddress=001122AABBCC, BTHENUM\Dev_A1B2C3D4E5F6", r"HWAddress=***, BTHENUM\Dev_***"),
            ("00-01-00-01-1a-2b-3c-4d-00-11-22-aa-bb-cc", "***"),
            // 時刻・日付・IP・USB の番号は残る
            (r"2026-12-29 19:56:01 192.0.2.10 USB\VID_303A&PID_1001\5&1a2b3c4d&0&2 0x80000000000000", r"2026-12-29 19:56:01 192.0.2.10 USB\VID_303A&PID_1001\5&1a2b3c4d&0&2 0x80000000000000"),
        ] {
            assert_eq!(h(text), want);
        }
    }

    #[test]
    fn hides_the_name_written_in_the_event() {
        let mut f = found();
        f.names.clear();
        f.add(&xml("Tcpip", 4199, "2026-12-29T10:56:01Z", ""), |_| Some("\u{200e}SEKI-PC で競合\r\n".into()));
        assert_eq!(f.events[0].message, "*** で競合");
        // PC の名前を変えた記録は、文ごと返さない
        assert_eq!(one("EventLog", 6011, "<Data>OLD-PC</Data>", Some("OLD-PC から")).unwrap().message, "");
    }

    #[test]
    fn counts_after_filtering() {
        let mut f = found();
        let time = "2026-12-29T10:56:01Z";
        for _ in 0..MAX_EVENTS {
            assert!(f.add(&xml("User32", 1, time, ""), |_| None));
            assert!(f.add(&xml("EventLog", 1, time, ""), |_| None));
        }
        assert_eq!((f.events.len(), f.truncated), (MAX_EVENTS, false));
        // 返さない種類は、いっぱいになった後も数えない
        assert!(f.add(&xml("User32", 1, time, ""), |_| None));
        assert!(!f.truncated);
        assert!(!f.add(&xml("EventLog", 1, time, ""), |_| None));
        assert_eq!((f.events.len(), f.truncated), (MAX_EVENTS, true));
    }

    #[test]
    fn the_answer_fits_and_newer_events_win() {
        // JSON にすると膨らむ文字 (改行・引用符) と日本語
        let event = |i: i64| WindowsEvent { at_ms: AT - i, provider: "EventLog".into(), event_id: 1, level: 4, message: "\r\n\"点".repeat(400) };
        let size = |out: &Out| {
            let mut b = Vec::new();
            native::write(&mut b, out).unwrap();
            b.len()
        };
        let out = fit("0".repeat(36), (0..MAX_EVENTS as i64).map(event).collect(), false);
        let bytes = size(&out);
        assert!((MAX_BYTES - 5000..=MAX_BYTES).contains(&bytes), "{bytes}");
        let Out::WindowsLog { events, truncated, .. } = out else { panic!() };
        assert!(truncated && events.len() < MAX_EVENTS);
        assert!(events.iter().enumerate().all(|(i, e)| e.at_ms == AT - i as i64));
        // 収まるならそのまま
        assert_eq!(fit("a".into(), vec![event(0)], false), Out::WindowsLog { id: "a".into(), events: vec![event(0)], truncated: false });
    }
}
