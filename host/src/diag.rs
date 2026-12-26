//! USB の端末の診断 (0.5.30〜。拡張の `diag_device`)。1 回再起動させ、起動の記録と問い合わせの答えから状態をまとめる。
//!
//! 再起動させるのは、NFC と血圧計の状態が起動のときにしか出ないため (ポートを開いただけで再起動することもある)。
//! それより前に落ちた理由は、端末のリングの記録 (`LOG DUMP`。ソフトリセットをまたいで残る) の区切り行から拾う。
//! 行の形は alc-app-s3 の docs/console-protocol.md。

use std::io;
use std::thread;
use std::time::{Duration, Instant};

use serialport::{FlowControl, SerialPort};

use crate::flash::{choose, devices, find_target, published_version, Failure};
use crate::native::{DiagReport, Out};

/// 端末を探して、名乗りが返るまで
const ANSWER_FOR: Duration = Duration::from_secs(15);
/// 名乗った後、NFC と血圧計の行を待つ上限 (NFC は 2 秒ごとに探し直す)
const SETTLE_FOR: Duration = Duration::from_secs(6);
/// `LOG DUMP` の終わりを待つ上限
const DUMP_FOR: Duration = Duration::from_secs(4);
const ASK_EVERY: Duration = Duration::from_secs(1);
const RETRY_EVERY: Duration = Duration::from_millis(300);
/// 溜める文字の上限 (ふつうは 20KB ほど)
const TEXT_MAX: usize = 512 * 1024;

/// `diag_device` の答え
pub fn answer(id: String, target: &str, serial: Option<&str>) -> Out {
    match diagnose(target, serial) {
        Ok((serial, report)) => Out::DiagDone { id, serial, report },
        Err(Failure { message, devices }) => Out::FlashError { id, message, devices },
    }
}

fn diagnose(target: &str, serial: Option<&str>) -> Result<(String, DiagReport), Failure> {
    let target = find_target(target)?;
    // 公開中の版は、端末に聞いている間に取る (取れなくても診断は出す)
    let published = thread::spawn(move || published_version(target));
    let (serial, text) = talk(serial)?;
    let mut report = parse(&text);
    // 起動の行を読み逃すことがある (0.5.31 の実機で 4 回に 1 回。記録も起動 1 回の分であふれて残らない)。1 度だけやり直す
    if report.nfc.is_none() || report.bp_bonded.is_none() {
        if let Ok((_, text)) = talk(Some(&serial).filter(|s| !s.is_empty()).map(String::as_str)) {
            report = merge(parse(&text), report);
        }
    }
    report.published = published.join().ok().flatten();
    Ok((serial, report))
}

/// 後の診断を使い、分からなかった所だけ前の物で補う
fn merge(new: DiagReport, old: DiagReport) -> DiagReport {
    DiagReport {
        version: new.version.or(old.version),
        published: None,
        flavor: new.flavor.or(old.flavor),
        nfc: new.nfc.or(old.nfc),
        bp_bonded: new.bp_bonded.or(old.bp_bonded),
        bp_enabled: new.bp_enabled.or(old.bp_enabled),
        crash: new.crash.or(old.crash),
        boot_log: new.boot_log || old.boot_log,
    }
}

/// 端末を再起動させて聞き、出てきた文字を全部返す
fn talk(serial: Option<&str>) -> Result<(String, String), Failure> {
    let until = Instant::now() + ANSWER_FOR;
    let mut serial = serial.map(str::to_string);
    let mut text = Vec::new();
    let mut last = "端末が見つかりません。PC 側の USB の口につないでいるか確かめてください".to_string();
    // 起動の途中で USB が切れたら開き直す。再起動させるのは 1 回だけ (何度もさせると終わらない)
    let mut restarted = false;
    let mut opened = false;
    while Instant::now() < until {
        if let Some((name, usb)) = choose(devices(), serial.as_deref())? {
            let found = usb.serial_number.unwrap_or_default();
            if !found.is_empty() {
                serial = Some(found.clone());
            }
            match serialport::new(&name, 115_200).flow_control(FlowControl::None).dtr_on_open(false).timeout(Duration::from_millis(100)).open() {
                Ok(mut port) => {
                    opened = true;
                    match session(&mut *port, &mut text, &mut restarted, until) {
                        Ok(true) => return Ok((found, String::from_utf8_lossy(&text).into_owned())),
                        _ => last = NO_ANSWER.into(),
                    }
                }
                // 1 度は開けたのに今は無い = つなぎ直しの途中。「答えない」のほうを残す
                Err(_) if opened => {}
                Err(e) => last = format!("端末のポートを開けません。点呼の画面など、端末を使っている画面を閉じてください ({e})"),
            }
        }
        thread::sleep(RETRY_EVERY);
    }
    Err(last.into())
}

const NO_ANSWER: &str = "端末が答えません。中身が空か、壊れている見込みです。「Station C6 を復旧」で書き直してください";

/// 1 回つないで聞く。名乗りが返らなければ `Ok(false)`、USB が切れたら `Err`
fn session(port: &mut dyn SerialPort, text: &mut Vec<u8>, restarted: &mut bool, until: Instant) -> io::Result<bool> {
    let answers = |t: &str| line(t, "DEVICE ").is_some();
    if !*restarted {
        // 答えた端末だけ再起動させる。中身が空の端末は USB が切れ続けていて、再起動の合図の途中で切れると
        // 合図が出たまま固まる (USB だけつながって見える。0.5.30 の実機)
        if !read_until(port, text, until, Some("DEVICE"), answers)? {
            return Ok(false);
        }
        *restarted = true;
        // USB Serial/JTAG の再起動 (espflash の書いた後と同じ順)
        port.write_data_terminal_ready(false)?;
        port.write_request_to_send(true)?;
        thread::sleep(Duration::from_millis(100));
        text.clear();
    }
    // 途中で切れて開き直したときも、合図を必ず下ろす
    port.write_request_to_send(false)?;
    if !read_until(port, text, until, Some("DEVICE"), answers)? {
        return Ok(false);
    }
    // NFC が使えるようになり、血圧計の登録も分かれば早く終わる
    read_until(port, text, Instant::now() + SETTLE_FOR, None, |t| {
        let r = parse(t);
        r.nfc == Some(true) && r.bp_bonded.is_some()
    })?;
    port.write_all(b"OMRON STATUS\nLOG DUMP\n")?;
    // 古いファームで終わりの行が来なくても、そこまでで診断する
    read_until(port, text, Instant::now() + DUMP_FOR, None, |t| line(t, "LOGDUMP END").is_some())?;
    Ok(true)
}

/// `done` になるまで読む。`ask` があれば 1 秒ごとに送る (起動の途中の問い合わせは落ちる)
fn read_until(port: &mut dyn SerialPort, text: &mut Vec<u8>, until: Instant, ask: Option<&str>, done: impl Fn(&str) -> bool) -> io::Result<bool> {
    let mut buf = [0; 4096];
    let mut asked: Option<Instant> = None;
    while Instant::now() < until && text.len() < TEXT_MAX {
        if let Some(q) = ask.filter(|_| asked.is_none_or(|t| t.elapsed() >= ASK_EVERY)) {
            asked = Some(Instant::now());
            match port.write_all(format!("{q}\n").as_bytes()) {
                Err(e) if e.kind() != io::ErrorKind::TimedOut => return Err(e),
                _ => {}
            }
        }
        match port.read(&mut buf) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                text.extend_from_slice(&buf[..n]);
                if done(&String::from_utf8_lossy(text)) {
                    return Ok(true);
                }
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// 改行まで届いた行のうち、`head` で始まる最後の行の残り
fn line<'a>(text: &'a str, head: &str) -> Option<&'a str> {
    let end = text.rfind('\n')?;
    text[..end].lines().rev().find_map(|l| l.trim_end().strip_prefix(head))
}

/// 端末の文字から分かることをまとめる。読めなかった物は `None`
fn parse(text: &str) -> DiagReport {
    let device = line(text, "DEVICE ").unwrap_or_default();
    let field = |key: &str| device.split_whitespace().find_map(|w| w.strip_prefix(key)).map(str::to_string);
    // 記録 (`LOGDUMP <行>`) は、最後の区切り行の後 = 今回の起動の分だけを状態に使う
    let dump: Vec<&str> = text.lines().filter_map(|l| l.trim_end().strip_prefix("LOGDUMP ")).collect();
    let boot = |l: &str| l.strip_prefix("--- BOOT reset=").and_then(|r| r.split_whitespace().next()).map(str::to_string);
    let this_boot = dump.iter().rposition(|l| boot(l).is_some()).map_or(0, |i| i + 1);
    let live = text.lines().map(str::trim_end).filter(|l| !l.starts_with("LOGDUMP "));
    let now: Vec<&str> = dump[this_boot..].iter().copied().chain(live).collect();
    let has = |head: &str| now.iter().any(|l| l.starts_with(head));

    let nfc = if has("EVT NFC_READY") {
        Some(true)
    } else {
        has("EVT NFC_INIT_NG").then_some(false)
    };
    let bp_bonded = if has(r#"{"type":"bp_bond","bonded":true}"#) || has("EVT BP_BOND saved") {
        Some(true)
    } else {
        (has(r#"{"type":"bp_bond","bonded":false}"#) || has("EVT BP_BOND none")).then_some(false)
    };
    DiagReport {
        version: field("VER="),
        published: None,
        flavor: field("FLAVOR="),
        nfc,
        bp_bonded,
        bp_enabled: line(text, "OMRON BP=").map(|v| v.starts_with('1')),
        boot_log: dump.iter().any(|l| boot(l).is_some()),
        // 端末の `is_crash_reset` と同じ種類。新しい順に最初の 1 つ
        crash: dump.iter().rev().filter_map(|l| boot(l)).find(|r| {
            matches!(r.as_str(), "panic" | "int_wdt" | "task_wdt" | "wdt" | "brownout" | "pwr_glitch" | "cpu_lockup")
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 実機の行 (2026-12-26、版 c076b33) に、前の起動の panic を足した物
    const REAL: &str = "ESP-ROM:esp32c6-20220919\r\nrst:0x15 (USB_UART_HPSYS),boot:0x6e\r\nDEVICE timecard VER=0.1.0+c076b33 CAPS=HCE FLAVOR=timecard-c6\r\n\
        {\"type\":\"bp_bond\",\"bonded\":false}\r\nOMRON BP=1\r\nLOGDUMP BEGIN\r\nLOGDUMP --- BOOT reset=poweron (1) ---\r\nLOGDUMP EVT NFC_READY port=0 sda=4 scl=5\r\n\
        LOGDUMP --- BOOT reset=panic (4) ---\r\nLOGDUMP --- BOOT reset=usb (11) ---\r\nLOGDUMP EVT NFC_INIT_NG rc=-3\r\nLOGDUMP EVT BP_BOND none rec=0 listed=0\r\nLOGDUMP END 6\r\n";

    #[test]
    fn reads_the_current_boot_and_the_last_crash() {
        let want = DiagReport {
            version: Some("0.1.0+c076b33".into()),
            published: None,
            flavor: Some("timecard-c6".into()),
            // 前の起動の NFC_READY は使わない
            nfc: Some(false),
            bp_bonded: Some(false),
            bp_enabled: Some(true),
            crash: Some("panic".into()),
            boot_log: true,
        };
        assert_eq!(parse(REAL), want);
    }

    #[test]
    fn nfc_found_later_counts_and_unknowns_stay_unknown() {
        let r = parse("EVT NFC_INIT_NG rc=-3\nEVT NFC_READY port=0\n{\"type\":\"bp_bond\",\"bonded\":true}\n");
        assert_eq!((r.nfc, r.bp_bonded), (Some(true), Some(true)));
        assert_eq!(parse("ESP-ROM\nInvalid header\n"), DiagReport::default());
        // 途中まで届いた行は読まない
        assert_eq!(line("DEVICE timecard VER=0.1", "DEVICE "), None);
    }

    #[test]
    fn a_second_look_fills_what_was_missed() {
        // 記録があふれて区切り行が無い: 異常な再起動は「無い」とは言えない
        let missed = parse("DEVICE timecard VER=1 FLAVOR=timecard-c6\nOMRON BP=0\nLOGDUMP BEGIN\nLOGDUMP EVT HEAP 1\nLOGDUMP END 1\n");
        assert_eq!((missed.nfc, missed.bp_bonded, missed.boot_log), (None, None, false));
        let got = merge(parse("EVT NFC_INIT_NG rc=-3\nEVT BP_BOND none rec=0 listed=0\n"), missed);
        assert_eq!((got.version.as_deref(), got.nfc, got.bp_bonded, got.bp_enabled), (Some("1"), Some(false), Some(false), Some(false)));
    }

    #[test]
    fn unknown_target_is_refused() {
        assert!(matches!(answer("a".into(), "x", None), Out::FlashError { .. }));
    }
}
