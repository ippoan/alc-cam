//! 点呼の画面の「印刷」(0.5.22〜): 拡張の `print_pdf` で来た PDF を、端末に紐づいたプリンターへ IPP/1.1 の Print-Job で
//! そのまま送る (ラスタ化はしない)。宛先は LAN のプリンターだけ (`printer_addr`)。
//!
//! attributes の組み立ては ippoan/alc-app-s3 の `crates/hub-core/src/printer.rs` (`ipp_print_job_header`) の移植。
//! document-format (0.5.25〜): 送る前に Get-Printer-Attributes で `document-format-supported` を聞き、`application/pdf` が
//! あれば application/pdf で送る (自動判別では PDF と見分けず白紙を出す機種がある)。無い・聞けないときは
//! application/octet-stream (プリンター側の自動判別。PDF を広告しないプリンターでも自動判別では印字できる)。
//! HTTP は自己更新と同じ ureq (平文の http、redirect は辿らない)。

use std::io::Read;
use std::net::Ipv4Addr;
use std::time::Duration;

use base64::Engine;

use crate::native::{Out, Sides};

/// IPP の port。宛先はこれだけ
pub const IPP_PORT: u16 = 631;
/// IPP の口 (AirPrint 標準)
const IPP_PATH: &str = "/ipp/print";
/// IPP の name の上限 (RFC 8011 の name(MAX) = 255 octets)
const MAX_NAME: usize = 255;
/// 送ってから答えまで (大きな PDF をプリンターが受け切るまで)。拡張は 120 秒で諦める
const TIMEOUT: Duration = Duration::from_secs(100);
/// 答えは status を読むだけ
const MAX_RESPONSE: u64 = 64 * 1024;
/// Get-Printer-Attributes の答えまで (印刷の前に聞くので短く)
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Get-Printer-Attributes の答え (requested-attributes を無視して全部返す機種もある)
const MAX_PROBE_RESPONSE: u64 = 1024 * 1024;
/// PDF と明示して送るときの document-format
const FORMAT_PDF: &str = "application/pdf";
/// プリンターの自動判別に任せるときの document-format
const FORMAT_AUTO: &str = "application/octet-stream";

/// 宛先の検証 (auth-worker の保存時・拡張・ここの 3 か所で同じ規則): IPv4 のプライベート範囲 (10/8, 172.16/12, 192.168/16) の
/// `a.b.c.d` か `a.b.c.d:631`。port は 631 だけ (省略時 631)。ホスト名は不可
pub fn printer_addr(printer: &str) -> Result<Ipv4Addr, String> {
    let host = match printer.split_once(':') {
        Some((host, "631")) => host,
        Some(_) => return Err("プリンターの port は 631 だけです".into()),
        None => printer,
    };
    let ip: Ipv4Addr = host.parse().map_err(|_| "プリンターは IPv4 のアドレス (a.b.c.d) で指定してください".to_string())?;
    if !ip.is_private() {
        return Err("プリンターは LAN のアドレス (10/8・172.16/12・192.168/16) だけです".into());
    }
    Ok(ip)
}

/// IPP 属性 1 個 (value-tag, name, value) を追記する
fn push_attr(buf: &mut Vec<u8>, tag: u8, name: &str, value: &str) {
    buf.push(tag);
    buf.extend_from_slice(&(name.len() as u16).to_be_bytes());
    buf.extend_from_slice(name.as_bytes());
    buf.extend_from_slice(&(value.len() as u16).to_be_bytes());
    buf.extend_from_slice(value.as_bytes());
}

/// IPP の name に入れられる形にする: 制御文字を除き 255 バイト以内 (文字の途中では切らない)。空なら `alc-cam`
fn ipp_name(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > MAX_NAME {
            break;
        }
        out.push(c);
    }
    if out.trim().is_empty() {
        "alc-cam".into()
    } else {
        out
    }
}

/// IPP の `sides` (job-template attribute、0.5.23〜) の keyword。片面も必ず明示する (プリンターの既定に任せない)
fn sides_keyword(sides: Sides) -> &'static str {
    match sides {
        Sides::OneSided => "one-sided",
        Sides::TwoSidedLongEdge => "two-sided-long-edge",
        Sides::TwoSidedShortEdge => "two-sided-short-edge",
    }
}

/// IPP/1.1 Get-Printer-Attributes (0x000B)。`requested-attributes` = `document-format-supported` だけを聞く (0.5.25〜)
pub fn get_printer_attributes_request(ip: Ipv4Addr) -> Vec<u8> {
    let mut buf = vec![
        0x01, 0x01, // version 1.1
        0x00, 0x0B, // operation: Get-Printer-Attributes
        0x00, 0x00, 0x00, 0x01, // request-id
        0x01, // operation-attributes-tag
    ];
    push_attr(&mut buf, 0x47, "attributes-charset", "utf-8");
    push_attr(&mut buf, 0x48, "attributes-natural-language", "en");
    push_attr(&mut buf, 0x45, "printer-uri", &format!("ipp://{ip}{IPP_PATH}"));
    push_attr(&mut buf, 0x42, "requesting-user-name", "alc-cam");
    push_attr(&mut buf, 0x44, "requested-attributes", "document-format-supported");
    buf.push(0x03); // end-of-attributes-tag
    buf
}

/// Get-Printer-Attributes の答え (IPP の body) から `document-format-supported` の値を全部読む。
/// status が successful-ok 系でない・形が崩れている (途中で切れている) ときは Err
pub fn document_formats(body: &[u8]) -> Result<Vec<String>, String> {
    response_status(200, body)?;
    let mut rest = body.get(8..).ok_or("プリンターの答えが短すぎます")?;
    let mut name = Vec::new();
    let mut formats = Vec::new();
    let take = |rest: &mut &[u8], n: usize| -> Result<Vec<u8>, String> {
        if rest.len() < n {
            return Err("プリンターの答えが途中で切れています".into());
        }
        let (head, tail) = rest.split_at(n);
        *rest = tail;
        Ok(head.to_vec())
    };
    loop {
        let tag = take(&mut rest, 1)?[0];
        match tag {
            0x03 => return Ok(formats),        // end-of-attributes-tag
            0x00..=0x0F => continue,           // 次の attribute group
            _ => {
                let len = take(&mut rest, 2)?;
                let n = take(&mut rest, u16::from_be_bytes([len[0], len[1]]) as usize)?;
                // 名前が空なら直前の属性の 2 つ目以降の値
                if !n.is_empty() {
                    name = n;
                }
                let len = take(&mut rest, 2)?;
                let value = take(&mut rest, u16::from_be_bytes([len[0], len[1]]) as usize)?;
                if name == b"document-format-supported" {
                    formats.push(String::from_utf8_lossy(&value).into_owned());
                }
            }
        }
    }
}

/// 使う document-format: プリンターが `application/pdf` を挙げていれば PDF、無い・聞けなかったら自動判別
pub fn choose_format(supported: &Result<Vec<String>, String>) -> &'static str {
    match supported {
        Ok(formats) if formats.iter().any(|f| f.trim().eq_ignore_ascii_case(FORMAT_PDF)) => FORMAT_PDF,
        _ => FORMAT_AUTO,
    }
}

/// 拡張へ返す形式の表示 (`print_done` の `format`・`print_error` の末尾)
pub fn format_label(format: &str) -> String {
    if format == FORMAT_AUTO {
        format!("{FORMAT_AUTO} (自動判別)")
    } else {
        format.into()
    }
}

/// IPP/1.1 Print-Job (0x0002) の operation attributes と job attributes (`sides`・`print-scaling`)。この後ろに PDF を連結して POST の body にする。
/// `format` は document-format (`choose_format`)
/// `fit` (0.5.24〜、端末ごとの設定) が true のときだけ `print-scaling` = `fit` を付けて用紙に合わせて縮小させる。false は付けない (プリンターの既定のまま)。
/// `ipp-attribute-fidelity` は付けない: 対応しない機種はその属性を無視して従来どおり刷る
pub fn print_job_header(ip: Ipv4Addr, job_name: &str, sides: Sides, fit: bool, format: &str) -> Vec<u8> {
    let mut buf = vec![
        0x01, 0x01, // version 1.1
        0x00, 0x02, // operation: Print-Job
        0x00, 0x00, 0x00, 0x01, // request-id
        0x01, // operation-attributes-tag
    ];
    push_attr(&mut buf, 0x47, "attributes-charset", "utf-8");
    push_attr(&mut buf, 0x48, "attributes-natural-language", "en");
    push_attr(&mut buf, 0x45, "printer-uri", &format!("ipp://{ip}{IPP_PATH}"));
    push_attr(&mut buf, 0x42, "requesting-user-name", "alc-cam");
    push_attr(&mut buf, 0x42, "job-name", &ipp_name(job_name));
    push_attr(&mut buf, 0x49, "document-format", format);
    buf.push(0x02); // job-attributes-tag
    push_attr(&mut buf, 0x44, "sides", sides_keyword(sides));
    if fit {
        push_attr(&mut buf, 0x44, "print-scaling", "fit");
    }
    buf.push(0x03); // end-of-attributes-tag
    buf
}

/// HTTP の status と IPP の応答の body から結果を決める。IPP の status-code が successful-ok 系 (0x0000〜0x00FF) なら Ok
pub fn response_status(http: u16, body: &[u8]) -> Result<(), String> {
    if http != 200 {
        return Err(format!("プリンターが HTTP {http} を返しました"));
    }
    let [_, _, hi, lo, ..] = *body else {
        return Err("プリンターの答えが短すぎます".into());
    };
    let status = u16::from_be_bytes([hi, lo]);
    if status <= 0x00FF {
        Ok(())
    } else {
        Err(format!("プリンターが断りました (IPP status 0x{status:04x})"))
    }
}

/// 宛先と PDF を確かめる。宛先と PDF の中身を返す (違えばプリンターには何も送らない)
pub fn request(printer: &str, pdf_base64: &str) -> Result<(Ipv4Addr, Vec<u8>), String> {
    let ip = printer_addr(printer)?;
    let pdf = base64::engine::general_purpose::STANDARD.decode(pdf_base64.trim()).map_err(|_| "PDF の base64 が読めません".to_string())?;
    if !pdf.starts_with(b"%PDF") {
        return Err("PDF ではありません".into());
    }
    Ok((ip, pdf))
}

/// Print-Job の body (header + PDF)
pub fn print_job_body(ip: Ipv4Addr, pdf: &[u8], job_name: &str, sides: Sides, fit: bool, format: &str) -> Vec<u8> {
    let mut body = print_job_header(ip, job_name, sides, fit, format);
    body.extend_from_slice(pdf);
    body
}

/// 送る (呼び手は別スレッド)。答えは `print_done` か `print_error`。先に形式を聞く (聞けなくても印刷は止めない)
pub fn answer(id: String, printer: &str, pdf_base64: &str, job_name: &str, sides: Sides, fit: bool) -> Out {
    let (ip, pdf) = match request(printer, pdf_base64) {
        Ok(v) => v,
        Err(message) => return Out::PrintError { id, message },
    };
    let format = choose_format(&probe_formats(ip));
    match send(ip, &print_job_body(ip, &pdf, job_name, sides, fit, format)) {
        Ok(()) => Out::PrintDone { id, format: format_label(format) },
        Err(message) => Out::PrintError { id, message: format!("{message} (形式: {})", format_label(format)) },
    }
}

/// Get-Printer-Attributes で document-format-supported を聞く (10 秒まで)
fn probe_formats(ip: Ipv4Addr) -> Result<Vec<String>, String> {
    let (http, body) = post(ip, &get_printer_attributes_request(ip), PROBE_TIMEOUT, MAX_PROBE_RESPONSE)?;
    if http != 200 {
        return Err(format!("プリンターが HTTP {http} を返しました"));
    }
    document_formats(&body)
}

fn send(ip: Ipv4Addr, body: &[u8]) -> Result<(), String> {
    let (http, buf) = post(ip, body, TIMEOUT, MAX_RESPONSE)?;
    response_status(http, &buf)
}

/// IPP の要求を POST して HTTP の status と body (`limit` まで) を返す
fn post(ip: Ipv4Addr, body: &[u8], timeout: Duration, limit: u64) -> Result<(u16, Vec<u8>), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .user_agent(concat!("alc-cam-host/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let url = format!("http://{ip}:{IPP_PORT}{IPP_PATH}");
    let mut res = agent
        .post(&url)
        .header("Content-Type", "application/ipp")
        .send(body)
        .map_err(|e| format!("プリンター ({ip}) に繋がりません: {e}"))?;
    let http = res.status().as_u16();
    let mut buf = Vec::new();
    res.body_mut()
        .as_reader()
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("プリンターの答えが読めません: {e}"))?;
    Ok((http, buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printer_addr_accepts_private_ipv4_on_631() {
        for (s, ip) in [
            ("192.168.1.20", [192, 168, 1, 20]),
            ("192.168.1.20:631", [192, 168, 1, 20]),
            ("10.0.0.1", [10, 0, 0, 1]),
            ("172.16.0.1:631", [172, 16, 0, 1]),
            ("172.31.255.254", [172, 31, 255, 254]),
        ] {
            assert_eq!(printer_addr(s), Ok(Ipv4Addr::from(ip)), "{s}");
        }
    }

    #[test]
    fn printer_addr_rejects_others() {
        for s in [
            "",
            "printer.local",
            "printer.local:631",
            "192.0.2.10",
            "8.8.8.8:631",
            "172.32.0.1",
            "172.15.255.255",
            "127.0.0.1",
            "169.254.1.1",
            "192.168.1.20:9100",
            "192.168.1.20:",
            "192.168.1.20:0631",
            "192.168.1.20:631:631",
            "192.168.1",
            "192.168.1.256",
            "192.168.01.20",
            " 192.168.1.20",
            "[::1]:631",
            "fd00::1",
        ] {
            assert!(printer_addr(s).is_err(), "{s}");
        }
    }

    #[test]
    fn header_layout() {
        let buf = print_job_header(Ipv4Addr::new(192, 168, 1, 20), "日報 1234", Sides::OneSided, true, FORMAT_PDF);
        // version 1.1 / Print-Job / request-id 1 / operation-attributes-tag
        assert_eq!(&buf[..9], &[1, 1, 0, 2, 0, 0, 0, 1, 1]);
        assert_eq!(*buf.last().unwrap(), 0x03);
        let mut want = Vec::new();
        push_attr(&mut want, 0x45, "printer-uri", "ipp://192.168.1.20/ipp/print");
        push_attr(&mut want, 0x42, "requesting-user-name", "alc-cam");
        push_attr(&mut want, 0x42, "job-name", "日報 1234");
        push_attr(&mut want, 0x49, "document-format", "application/pdf");
        assert!(buf.windows(want.len()).any(|w| w == want.as_slice()));
        let auto = print_job_header(Ipv4Addr::new(192, 168, 1, 20), "x", Sides::OneSided, true, FORMAT_AUTO);
        let mut want = Vec::new();
        push_attr(&mut want, 0x49, "document-format", "application/octet-stream");
        assert!(auto.windows(want.len()).any(|w| w == want.as_slice()));
    }

    #[test]
    fn get_printer_attributes_layout() {
        let buf = get_printer_attributes_request(Ipv4Addr::new(192, 168, 1, 20));
        // version 1.1 / Get-Printer-Attributes / request-id 1 / operation-attributes-tag
        assert_eq!(&buf[..9], &[1, 1, 0, 0x0B, 0, 0, 0, 1, 1]);
        let mut want = Vec::new();
        push_attr(&mut want, 0x47, "attributes-charset", "utf-8");
        push_attr(&mut want, 0x48, "attributes-natural-language", "en");
        push_attr(&mut want, 0x45, "printer-uri", "ipp://192.168.1.20/ipp/print");
        push_attr(&mut want, 0x42, "requesting-user-name", "alc-cam");
        push_attr(&mut want, 0x44, "requested-attributes", "document-format-supported");
        want.push(0x03);
        assert_eq!(&buf[9..], want.as_slice());
    }

    /// Get-Printer-Attributes の答えの組み立て (テスト用)。status 0x0000、printer-attributes に document-format-supported (1setOf)
    fn printer_response(formats: &[&str]) -> Vec<u8> {
        let mut buf = vec![1, 1, 0, 0, 0, 0, 0, 1, 0x01];
        push_attr(&mut buf, 0x47, "attributes-charset", "utf-8");
        push_attr(&mut buf, 0x48, "attributes-natural-language", "en");
        buf.push(0x04); // printer-attributes-tag
        push_attr(&mut buf, 0x44, "sides-supported", "one-sided");
        for (i, f) in formats.iter().enumerate() {
            // 2 つ目以降は名前が空 (additional value)
            push_attr(&mut buf, 0x49, if i == 0 { "document-format-supported" } else { "" }, f);
        }
        push_attr(&mut buf, 0x49, "document-format-default", "application/pdf");
        buf.push(0x03);
        buf
    }

    #[test]
    fn document_formats_reads_supported_list() {
        let with_pdf = printer_response(&["application/octet-stream", "image/urf", "application/pdf"]);
        assert_eq!(document_formats(&with_pdf).unwrap(), ["application/octet-stream", "image/urf", "application/pdf"]);
        // 後ろの document-format-default は数えない
        let without_pdf = printer_response(&["application/octet-stream", "image/pwg-raster"]);
        assert_eq!(document_formats(&without_pdf).unwrap(), ["application/octet-stream", "image/pwg-raster"]);
        assert_eq!(document_formats(&printer_response(&[])).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn document_formats_rejects_broken_responses() {
        let ok = printer_response(&["application/pdf"]);
        // 途中で切れている (end-of-attributes-tag まで届かない)
        for cut in [3, 8, 12, ok.len() - 1] {
            assert!(document_formats(&ok[..cut]).is_err(), "{cut}");
        }
        // 長さが残りを超える
        let mut long = ok[..9].to_vec();
        long.extend_from_slice(&[0x47, 0xFF, 0xFF, b'a']);
        assert!(document_formats(&long).is_err());
        // IPP の status がエラー
        let mut refused = ok.clone();
        refused[2..4].copy_from_slice(&[0x04, 0x00]);
        assert!(document_formats(&refused).is_err());
        assert!(document_formats(&[]).is_err());
    }

    #[test]
    fn choose_format_prefers_pdf_only_when_advertised() {
        let ok = |v: &[&str]| Ok(v.iter().map(|s| s.to_string()).collect());
        assert_eq!(choose_format(&ok(&["application/octet-stream", "application/pdf"])), "application/pdf");
        assert_eq!(choose_format(&ok(&["Application/PDF"])), "application/pdf");
        assert_eq!(choose_format(&ok(&["application/octet-stream", "image/urf"])), "application/octet-stream");
        assert_eq!(choose_format(&ok(&[])), "application/octet-stream");
        assert_eq!(choose_format(&Err("繋がりません".into())), "application/octet-stream");
        assert_eq!(format_label(FORMAT_PDF), "application/pdf");
        assert_eq!(format_label(FORMAT_AUTO), "application/octet-stream (自動判別)");
    }

    #[test]
    fn header_has_sides_and_print_scaling_in_job_attributes() {
        for (sides, value) in [
            (Sides::OneSided, "one-sided"),
            (Sides::TwoSidedLongEdge, "two-sided-long-edge"),
            (Sides::TwoSidedShortEdge, "two-sided-short-edge"),
        ] {
            for fit in [true, false] {
                let buf = print_job_header(Ipv4Addr::new(192, 168, 1, 20), "x", sides, fit, FORMAT_AUTO);
                // operation attributes の後に job-attributes-tag (0x02) → sides → (fit のときだけ) print-scaling=fit (どちらも keyword 0x44) → end-of-attributes-tag
                let mut want = vec![0x02];
                push_attr(&mut want, 0x44, "sides", value);
                if fit {
                    push_attr(&mut want, 0x44, "print-scaling", "fit");
                }
                want.push(0x03);
                assert!(buf.ends_with(&want), "{value} {fit}");
                assert_eq!(buf.windows(5).filter(|w| *w == b"sides").count(), 1);
                assert_eq!(buf.windows(13).filter(|w| *w == b"print-scaling").count(), usize::from(fit));
                assert_eq!(buf.windows(22).filter(|w| *w == b"ipp-attribute-fidelity").count(), 0);
            }
        }
    }

    #[test]
    fn push_attr_encodes_lengths() {
        let mut buf = Vec::new();
        push_attr(&mut buf, 0x42, "ab", "xyz");
        assert_eq!(buf, [0x42, 0, 2, b'a', b'b', 0, 3, b'x', b'y', b'z']);
    }

    #[test]
    fn ipp_name_is_clean_and_short() {
        assert_eq!(ipp_name("a\nb\tc"), "abc");
        assert_eq!(ipp_name(""), "alc-cam");
        assert_eq!(ipp_name("\r\n "), "alc-cam");
        let long = ipp_name(&"あ".repeat(200));
        assert!(long.len() <= MAX_NAME);
        assert_eq!(long.chars().count(), MAX_NAME / 3);
    }

    #[test]
    fn response_status_reads_ipp_status() {
        assert_eq!(response_status(200, &[1, 1, 0, 0, 0, 0, 0, 1, 3]), Ok(()));
        // successful-ok-ignored-or-substituted-attributes
        assert_eq!(response_status(200, &[1, 1, 0, 1]), Ok(()));
        let e = response_status(200, &[1, 1, 0x04, 0x0a, 0, 0, 0, 1]).unwrap_err();
        assert!(e.contains("0x040a"), "{e}");
        assert!(response_status(200, &[1, 1, 0x01, 0x00]).is_err());
        assert!(response_status(200, &[1, 1, 0]).unwrap_err().contains("短すぎ"));
        assert!(response_status(426, &[1, 1, 0, 0]).unwrap_err().contains("426"));
    }

    #[test]
    fn request_checks_printer_and_pdf() {
        let pdf = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4\nbody");
        let (ip, pdf_bytes) = request("192.168.1.20:631", &pdf).unwrap();
        assert_eq!(ip, Ipv4Addr::new(192, 168, 1, 20));
        assert_eq!(pdf_bytes, b"%PDF-1.4\nbody");
        let body = print_job_body(ip, &pdf_bytes, "x", Sides::TwoSidedShortEdge, false, FORMAT_PDF);
        assert!(body.ends_with(b"%PDF-1.4\nbody"));
        assert!(body.starts_with(&print_job_header(ip, "x", Sides::TwoSidedShortEdge, false, FORMAT_PDF)));

        assert!(request("printer.local", &pdf).is_err());
        assert!(request("192.168.1.20", "!!!").unwrap_err().contains("base64"));
        let not_pdf = base64::engine::general_purpose::STANDARD.encode(b"<html>");
        assert!(request("192.168.1.20", &not_pdf).unwrap_err().contains("PDF"));
        assert!(request("192.168.1.20", "").unwrap_err().contains("PDF"));
    }

    #[test]
    fn answer_does_not_send_bad_requests() {
        assert!(matches!(answer("p1".into(), "8.8.8.8", "", "x", Sides::OneSided, true), Out::PrintError { id, .. } if id == "p1"));
    }
}
