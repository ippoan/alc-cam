//! 点呼の画面の「印刷」(0.5.22〜): 拡張の `print_pdf` で来た PDF を、端末に紐づいたプリンターへ IPP/1.1 の Print-Job で
//! そのまま送る (ラスタ化はしない)。宛先は LAN のプリンターだけ (`printer_addr`)。
//!
//! attributes の組み立ては ippoan/alc-app-s3 の `crates/hub-core/src/printer.rs` (`ipp_print_job_header`) の移植。
//! document-format (0.5.25〜): 送る前に Get-Printer-Attributes で `document-format-supported` を聞き、`application/pdf` が
//! あれば application/pdf で送る (自動判別では PDF と見分けず白紙を出す機種がある)。無い・聞けないときは
//! application/octet-stream (プリンター側の自動判別。PDF を広告しないプリンターでも自動判別では印字できる)。
//! HTTP は自己更新と同じ ureq (平文の http、redirect は辿らない)。
//!
//! 機種名 (0.5.27〜、`printer_info`): 同じ Get-Printer-Attributes で `printer-make-and-model` も聞き、機種名と扱える形式を返す
//! (alc-app が機種ごとの共有の設定を引くため)。繋がらない・答えが読めないときはエラーにせず「分からない」(機種名 null・形式は空) を返す。
//!
//! LPR (0.5.26〜、`protocol` = `lpr`): IPP では受けても刷れない機種 (Canon iR-ADV の PDF ダイレクトプリント) のため、同じ IP の
//! 515 へ LPR (RFC 1179) で PDF をそのまま送る。キューは `lp` (Canon のマニュアルの LPD のキュー名 LP / SPOOL / DIRECT のうち、
//! 本体のスプールの設定に従うもの)。片面両面・縮小は送れない (プリンターの既定のまま)。std の TcpStream だけで送る。

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::time::Duration;

use base64::Engine;

use crate::native::{Out, Protocol, Sides};

/// Get-Printer-Attributes の答えから読んだもの
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PrinterAttributes {
    /// `printer-make-and-model` (0.5.27〜)。無い・空なら None
    pub model: Option<String>,
    /// `document-format-supported` の値 (並びはプリンターの答えのまま)
    pub formats: Vec<String>,
}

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
/// LPR (RFC 1179) の port。宛先の IP は IPP と同じ
pub const LPR_PORT: u16 = 515;
/// LPR のキュー名 (Canon の LPD の `LP`: 本体のスプールの設定に従う)
const LPR_QUEUE: &str = "lp";
/// LPR の control file の H (送った host) と P (user)、control file / data file の名前の末尾
const LPR_NAME: &str = "alc-cam";
/// LPR の control file の J・N の上限 (RFC 1179 の J は 99 文字まで)
const LPR_MAX_NAME: usize = 99;
/// LPR で送ったときの `print_done` の `format`
pub const FORMAT_LPR: &str = "LPR (application/pdf)";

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

/// IPP/1.1 Get-Printer-Attributes (0x000B)。`requested-attributes` (1setOf keyword) = `document-format-supported` (0.5.25〜) と
/// `printer-make-and-model` (0.5.27〜)。2 つ目の値は名前の長さ 0 (additional value)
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
    push_attr(&mut buf, 0x44, "", "printer-make-and-model");
    buf.push(0x03); // end-of-attributes-tag
    buf
}

/// `printer-make-and-model` の値 1 つを文字列にする。0x41 textWithoutLanguage / 0x42 nameWithoutLanguage はそのまま、
/// 0x35 textWithLanguage / 0x36 nameWithLanguage は先頭の言語タグ (長さ 2 バイト + 値) を剥がして本文 (長さ 2 バイト + 値) を取る。
/// それ以外の tag (no-value 等)・形が崩れているものは None
fn model_text(tag: u8, value: &[u8]) -> Option<String> {
    let text = match tag {
        0x41 | 0x42 => value,
        0x35 | 0x36 => {
            let (len, rest) = value.split_first_chunk::<2>()?;
            let rest = rest.get(u16::from_be_bytes(*len) as usize..)?;
            let (len, rest) = rest.split_first_chunk::<2>()?;
            rest.get(..u16::from_be_bytes(*len) as usize)?
        }
        _ => return None,
    };
    let text = String::from_utf8_lossy(text).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Get-Printer-Attributes の答え (IPP の body) から `document-format-supported` の値を全部と、`printer-make-and-model` の
/// 最初の値 (0.5.27〜) を読む。status が successful-ok 系でない・形が崩れている (途中で切れている) ときは Err
pub fn printer_attributes(body: &[u8]) -> Result<PrinterAttributes, String> {
    response_status(200, body)?;
    let mut rest = body.get(8..).ok_or("プリンターの答えが短すぎます")?;
    let mut name = Vec::new();
    let mut attrs = PrinterAttributes::default();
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
            0x03 => return Ok(attrs),          // end-of-attributes-tag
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
                    attrs.formats.push(String::from_utf8_lossy(&value).into_owned());
                } else if name == b"printer-make-and-model" && attrs.model.is_none() {
                    attrs.model = model_text(tag, &value);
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

/// 送る (呼び手は別スレッド)。答えは `print_done` か `print_error`。IPP は先に形式を聞く (聞けなくても印刷は止めない)。
/// LPR は形式を聞かず、`sides`・`fit` も使わない
pub fn answer(id: String, printer: &str, pdf_base64: &str, job_name: &str, sides: Sides, fit: bool, protocol: Protocol) -> Out {
    let (ip, pdf) = match request(printer, pdf_base64) {
        Ok(v) => v,
        Err(message) => return Out::PrintError { id, message },
    };
    if protocol == Protocol::Lpr {
        let addr = SocketAddr::V4(SocketAddrV4::new(ip, LPR_PORT));
        return match send_lpr(addr, lpr_job_number(), job_name, &pdf) {
            Ok(()) => Out::PrintDone { id, format: FORMAT_LPR.into() },
            Err(message) => Out::PrintError { id, message: format!("{message} (形式: {FORMAT_LPR})") },
        };
    }
    let format = choose_format(&probe(SocketAddrV4::new(ip, IPP_PORT)).map(|a| a.formats));
    match send(ip, &print_job_body(ip, &pdf, job_name, sides, fit, format)) {
        Ok(()) => Out::PrintDone { id, format: format_label(format) },
        Err(message) => Out::PrintError { id, message: format!("{message} (形式: {})", format_label(format)) },
    }
}

/// `printer_info` (0.5.27〜) の答え (呼び手は別スレッド)。宛先が違えば `print_error` (プリンターには何も送らない)。
/// 宛先が正しければ必ず `printer_info`: 繋がらない・答えが読めないときは機種名 null・形式は空
pub fn info(id: String, printer: &str) -> Out {
    match printer_addr(printer) {
        Ok(ip) => info_at(id, SocketAddrV4::new(ip, IPP_PORT)),
        Err(message) => Out::PrintError { id, message },
    }
}

/// `info` の本体 (宛先の検査の後)。テストは 127.0.0.1 の偽物へ向ける
fn info_at(id: String, addr: SocketAddrV4) -> Out {
    let PrinterAttributes { model, formats } = probe(addr).unwrap_or_default();
    Out::PrinterInfo { id, model, formats }
}

/// Get-Printer-Attributes で document-format-supported と printer-make-and-model を聞く (10 秒まで)
fn probe(addr: SocketAddrV4) -> Result<PrinterAttributes, String> {
    let (http, body) = post(addr, &get_printer_attributes_request(*addr.ip()), PROBE_TIMEOUT, MAX_PROBE_RESPONSE)?;
    if http != 200 {
        return Err(format!("プリンターが HTTP {http} を返しました"));
    }
    printer_attributes(&body)
}

fn send(ip: Ipv4Addr, body: &[u8]) -> Result<(), String> {
    let (http, buf) = post(SocketAddrV4::new(ip, IPP_PORT), body, TIMEOUT, MAX_RESPONSE)?;
    response_status(http, &buf)
}

/// IPP の要求を POST して HTTP の status と body (`limit` まで) を返す。`addr` は本番では `<ip>:631`
fn post(addr: SocketAddrV4, body: &[u8], timeout: Duration, limit: u64) -> Result<(u16, Vec<u8>), String> {
    let ip = addr.ip();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .user_agent(concat!("alc-cam-host/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let url = format!("http://{addr}{IPP_PATH}");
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

/// LPR の job 番号 (000〜999)。同じ host から続けて送ったジョブがプリンターで混ざらないよう時刻から作る
fn lpr_job_number() -> u16 {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos() as u64 + d.as_secs()).unwrap_or(0);
    (nanos % 1000) as u16
}

/// control file の 1 行に入れられる形にする: 制御文字を除き 99 バイト以内 (文字の途中では切らない)。空なら `alc-cam`
fn lpr_name(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > LPR_MAX_NAME {
            break;
        }
        out.push(c);
    }
    if out.trim().is_empty() {
        LPR_NAME.into()
    } else {
        out
    }
}

/// data file の名前 `dfA<job#3 桁><host>`
fn lpr_data_name(job: u16) -> String {
    format!("dfA{job:03}{LPR_NAME}")
}

/// control file の名前 `cfA<job#3 桁><host>`
fn lpr_control_name(job: u16) -> String {
    format!("cfA{job:03}{LPR_NAME}")
}

/// receive job (02): `\x02<queue>\n`
pub fn lpr_receive_job() -> Vec<u8> {
    format!("\x02{LPR_QUEUE}\n").into_bytes()
}

/// control file の中身。`l` は無加工 (PDF をそのまま) で 1 回印字。バナーページ (`L`) は付けない
pub fn lpr_control_file(job: u16, job_name: &str) -> Vec<u8> {
    let name = lpr_name(job_name);
    let data = lpr_data_name(job);
    format!("H{LPR_NAME}\nP{LPR_NAME}\nJ{name}\nl{data}\nU{data}\nN{name}\n").into_bytes()
}

/// receive control file (02) / receive data file (03) の subcommand: `<code><len> <name>\n`
pub fn lpr_subcommand(code: u8, len: usize, name: &str) -> Vec<u8> {
    let mut buf = vec![code];
    buf.extend_from_slice(format!("{len} {name}\n").as_bytes());
    buf
}

/// プリンターの ack (1 バイト) を読む。0 なら Ok、それ以外・切れたらどの段かを付けて Err
pub fn read_lpr_ack(r: &mut impl Read, stage: &str) -> Result<(), String> {
    let mut ack = [0u8; 1];
    match r.read(&mut ack) {
        Ok(0) => Err(format!("プリンターが {stage} の答えの前に切りました (LPR)")),
        Ok(_) if ack[0] == 0 => Ok(()),
        Ok(_) => Err(format!("プリンターが {stage} を断りました (LPR ack 0x{:02x})", ack[0])),
        Err(e) => Err(format!("プリンターの {stage} の答えが読めません (LPR): {e}")),
    }
}

/// LPR で 1 ジョブ送る: receive job → control file → data file (PDF + 0x00)。各段で ack 0 を待つ
pub fn send_lpr(addr: SocketAddr, job: u16, job_name: &str, pdf: &[u8]) -> Result<(), String> {
    let ip = addr.ip();
    let mut s = TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).map_err(|e| format!("プリンター ({ip}:{}) に繋がりません (LPR): {e}", addr.port()))?;
    s.set_read_timeout(Some(TIMEOUT)).and_then(|()| s.set_write_timeout(Some(TIMEOUT))).map_err(|e| format!("LPR の接続を設定できません: {e}"))?;
    let write = |s: &mut TcpStream, buf: &[u8], stage: &str| s.write_all(buf).map_err(|e| format!("プリンターへ {stage} を送れません (LPR): {e}"));

    write(&mut s, &lpr_receive_job(), "受付 (receive job)")?;
    read_lpr_ack(&mut s, "受付 (receive job)")?;

    let control = lpr_control_file(job, job_name);
    write(&mut s, &lpr_subcommand(0x02, control.len(), &lpr_control_name(job)), "control file の見出し")?;
    read_lpr_ack(&mut s, "control file の見出し")?;
    write(&mut s, &control, "control file")?;
    write(&mut s, &[0], "control file")?;
    read_lpr_ack(&mut s, "control file")?;

    write(&mut s, &lpr_subcommand(0x03, pdf.len(), &lpr_data_name(job)), "data file の見出し")?;
    read_lpr_ack(&mut s, "data file の見出し")?;
    write(&mut s, pdf, "PDF")?;
    write(&mut s, &[0], "PDF")?;
    read_lpr_ack(&mut s, "PDF (data file)")?;
    Ok(())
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
        // 1setOf の 2 つ目は名前の長さ 0
        want.extend_from_slice(&[0x44, 0, 0]);
        want.extend_from_slice(&22u16.to_be_bytes());
        want.extend_from_slice(b"printer-make-and-model");
        want.push(0x03);
        assert_eq!(&buf[9..], want.as_slice());
    }

    /// Get-Printer-Attributes の答えの組み立て (テスト用)。status 0x0000、printer-attributes に document-format-supported (1setOf)
    fn printer_response(formats: &[&str]) -> Vec<u8> {
        printer_response_with(formats, &[])
    }

    /// `printer_response` の printer-attributes の先頭に `extra` (組み立て済みの属性) を入れたもの
    fn printer_response_with(formats: &[&str], extra: &[u8]) -> Vec<u8> {
        let mut buf = vec![1, 1, 0, 0, 0, 0, 0, 1, 0x01];
        push_attr(&mut buf, 0x47, "attributes-charset", "utf-8");
        push_attr(&mut buf, 0x48, "attributes-natural-language", "en");
        buf.push(0x04); // printer-attributes-tag
        buf.extend_from_slice(extra);
        push_attr(&mut buf, 0x44, "sides-supported", "one-sided");
        for (i, f) in formats.iter().enumerate() {
            // 2 つ目以降は名前が空 (additional value)
            push_attr(&mut buf, 0x49, if i == 0 { "document-format-supported" } else { "" }, f);
        }
        push_attr(&mut buf, 0x49, "document-format-default", "application/pdf");
        buf.push(0x03);
        buf
    }

    fn document_formats(body: &[u8]) -> Result<Vec<String>, String> {
        printer_attributes(body).map(|a| a.formats)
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

    /// `*WithLanguage` (0x35 / 0x36) の値: 言語タグ (長さ + 値) と本文 (長さ + 値)
    fn with_language(lang: &str, text: &str) -> Vec<u8> {
        let mut v = (lang.len() as u16).to_be_bytes().to_vec();
        v.extend_from_slice(lang.as_bytes());
        v.extend_from_slice(&(text.len() as u16).to_be_bytes());
        v.extend_from_slice(text.as_bytes());
        v
    }

    /// 値がバイト列の属性 1 個
    fn push_raw(buf: &mut Vec<u8>, tag: u8, name: &str, value: &[u8]) {
        buf.push(tag);
        buf.extend_from_slice(&(name.len() as u16).to_be_bytes());
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(&(value.len() as u16).to_be_bytes());
        buf.extend_from_slice(value);
    }

    #[test]
    fn printer_attributes_reads_make_and_model() {
        // 0x41 textWithoutLanguage / 0x42 nameWithoutLanguage はそのまま
        for tag in [0x41, 0x42] {
            let mut extra = Vec::new();
            push_attr(&mut extra, tag, "printer-make-and-model", "Canon iR-ADV C3530");
            let got = printer_attributes(&printer_response_with(&["application/pdf"], &extra)).unwrap();
            assert_eq!(got, PrinterAttributes { model: Some("Canon iR-ADV C3530".into()), formats: vec!["application/pdf".into()] }, "{tag:#x}");
        }
        // 0x35 textWithLanguage / 0x36 nameWithLanguage は言語タグを剥がす
        for tag in [0x35, 0x36] {
            let mut extra = Vec::new();
            push_raw(&mut extra, tag, "printer-make-and-model", &with_language("ja", "EPSON PX-M6011F"));
            let got = printer_attributes(&printer_response_with(&[], &extra)).unwrap();
            assert_eq!(got.model.as_deref(), Some("EPSON PX-M6011F"), "{tag:#x}");
            assert!(got.formats.is_empty());
        }
        // 前後の空白は落とす・最初の値だけ (後ろの additional value は使わない)
        let mut extra = Vec::new();
        push_attr(&mut extra, 0x41, "printer-make-and-model", " Brother MFC-L8610CDW ");
        push_attr(&mut extra, 0x41, "", "2 つ目");
        let got = printer_attributes(&printer_response_with(&["image/urf"], &extra)).unwrap();
        assert_eq!(got.model.as_deref(), Some("Brother MFC-L8610CDW"));
        assert_eq!(got.formats, ["image/urf"]);
    }

    #[test]
    fn printer_attributes_without_model() {
        // 機種名が無い (requested-attributes を無視して返さない機種)
        let got = printer_attributes(&printer_response(&["application/pdf"])).unwrap();
        assert_eq!(got, PrinterAttributes { model: None, formats: vec!["application/pdf".into()] });
        // 空・no-value (0x13)・崩れた WithLanguage は None (答え全体は読める)
        let mut broken_lang = (10u16).to_be_bytes().to_vec();
        broken_lang.extend_from_slice(b"ja");
        for (tag, value) in [(0x41, Vec::new()), (0x41, b"  ".to_vec()), (0x13, Vec::new()), (0x35, broken_lang), (0x36, vec![0])] {
            let mut extra = Vec::new();
            push_raw(&mut extra, tag, "printer-make-and-model", &value);
            let got = printer_attributes(&printer_response_with(&["application/pdf"], &extra)).unwrap();
            assert_eq!(got.model, None, "{tag:#x} {value:?}");
            assert_eq!(got.formats, ["application/pdf"]);
        }
        // 答えそのものが崩れていれば Err (printer_info では「分からない」になる)
        let mut extra = Vec::new();
        push_attr(&mut extra, 0x41, "printer-make-and-model", "X");
        let ok = printer_response_with(&[], &extra);
        assert!(printer_attributes(&ok[..ok.len() - 1]).is_err());
    }

    #[test]
    fn info_rejects_bad_printer_without_sending() {
        for printer in ["8.8.8.8", "printer.local", "192.168.1.20:9100", ""] {
            assert!(matches!(info("i1".into(), printer), Out::PrintError { id, .. } if id == "i1"), "{printer}");
        }
    }

    #[test]
    fn info_unreachable_is_unknown_not_error() {
        // 閉じた port (繋がらない) は機種名 null・形式は空
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let got = info_at("i2".into(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
        assert!(matches!(got, Out::PrinterInfo { ref id, model: None, ref formats } if id == "i2" && formats.is_empty()), "{got:?}");
    }

    /// 1 回だけ HTTP で `status` と `body` を返す偽のプリンター。受けた IPP の body を返す
    fn fake_ipp(status: &'static str, body: Vec<u8>) -> (SocketAddrV4, std::thread::JoinHandle<Vec<u8>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            // ヘッダの終わりまで読み、Content-Length の分だけ body を読む
            let (head_end, len) = loop {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "要求の途中で切れた");
                got.extend_from_slice(&buf[..n]);
                if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&got[..i]).to_ascii_lowercase();
                    let len = head.lines().find_map(|l| l.strip_prefix("content-length:")).map(|v| v.trim().parse::<usize>().unwrap()).unwrap();
                    break (i + 4, len);
                }
            };
            while got.len() < head_end + len {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "body の途中で切れた");
                got.extend_from_slice(&buf[..n]);
            }
            let head = format!("HTTP/1.1 {status}\r\nContent-Type: application/ipp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            s.write_all(head.as_bytes()).unwrap();
            s.write_all(&body).unwrap();
            got[head_end..].to_vec()
        });
        (SocketAddrV4::new(Ipv4Addr::LOCALHOST, port), handle)
    }

    #[test]
    fn info_reads_model_and_formats_from_printer() {
        let mut extra = Vec::new();
        push_raw(&mut extra, 0x35, "printer-make-and-model", &with_language("en", "Canon iR-ADV C3530"));
        let (addr, printer) = fake_ipp("200 OK", printer_response_with(&["application/octet-stream", "application/pdf"], &extra));
        let got = info_at("i3".into(), addr);
        assert_eq!(printer.join().unwrap(), get_printer_attributes_request(Ipv4Addr::LOCALHOST));
        match got {
            Out::PrinterInfo { id, model, formats } => {
                assert_eq!(id, "i3");
                assert_eq!(model.as_deref(), Some("Canon iR-ADV C3530"));
                assert_eq!(formats, ["application/octet-stream", "application/pdf"]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn info_unreadable_answer_is_unknown() {
        // HTTP 200 以外・IPP のエラー・崩れた body は、どれも機種名 null・形式は空
        let mut refused = printer_response(&["application/pdf"]);
        refused[2..4].copy_from_slice(&[0x04, 0x00]);
        for (status, body) in [("404 Not Found", printer_response(&["application/pdf"])), ("200 OK", refused), ("200 OK", vec![1, 1, 0, 0, 0, 0, 0, 1, 0x01])] {
            let (addr, printer) = fake_ipp(status, body);
            let got = info_at("i4".into(), addr);
            printer.join().unwrap();
            assert!(matches!(got, Out::PrinterInfo { model: None, ref formats, .. } if formats.is_empty()), "{status} {got:?}");
        }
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
        for protocol in [Protocol::Ipp, Protocol::Lpr] {
            assert!(matches!(answer("p1".into(), "8.8.8.8", "", "x", Sides::OneSided, true, protocol), Out::PrintError { id, .. } if id == "p1"));
        }
    }

    #[test]
    fn lpr_commands_layout() {
        assert_eq!(lpr_receive_job(), b"\x02lp\n");
        assert_eq!(
            lpr_control_file(7, "日報 1234"),
            "Halc-cam\nPalc-cam\nJ日報 1234\nldfA007alc-cam\nUdfA007alc-cam\nN日報 1234\n".as_bytes()
        );
        // 改行は入れない (行が割れる)・空は alc-cam・99 バイトまで
        let c = String::from_utf8(lpr_control_file(123, "a\nb")).unwrap();
        assert!(c.contains("\nJab\n") && c.contains("ldfA123alc-cam\n"), "{c}");
        assert!(String::from_utf8(lpr_control_file(0, "\r\n")).unwrap().contains("\nJalc-cam\n"));
        assert_eq!(lpr_name(&"あ".repeat(50)).len(), 99);
        assert_eq!(lpr_subcommand(0x02, 61, &lpr_control_name(7)), b"\x0261 cfA007alc-cam\n");
        assert_eq!(lpr_subcommand(0x03, 12345, &lpr_data_name(999)), b"\x0312345 dfA999alc-cam\n");
        assert!(lpr_job_number() < 1000);
    }

    #[test]
    fn lpr_ack() {
        assert_eq!(read_lpr_ack(&mut &[0u8][..], "受付"), Ok(()));
        let e = read_lpr_ack(&mut &[1u8][..], "受付").unwrap_err();
        assert!(e.contains("受付") && e.contains("0x01"), "{e}");
        assert!(read_lpr_ack(&mut &[][..], "PDF").unwrap_err().contains("切りました"));
    }

    /// 偽の LPD: ack を `acks` の順に返しながら受けたバイト列を全部返す (`acks` が尽きたら切る)
    fn fake_lpd(acks: Vec<u8>) -> (SocketAddr, std::thread::JoinHandle<Vec<u8>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            // 送り手は 1 段ごとに ack を待つので、読めたら 1 段と数える (受付・見出し・control file + 0・見出し・PDF + 0)
            let mut stages = [b'\n', b'\n', 0, b'\n', 0].into_iter();
            for ack in acks {
                let end = stages.next().unwrap();
                loop {
                    let n = s.read(&mut buf).unwrap();
                    if n == 0 {
                        return got;
                    }
                    got.extend_from_slice(&buf[..n]);
                    if buf[n - 1] == end {
                        break;
                    }
                }
                s.write_all(&[ack]).unwrap();
            }
            got
        });
        (addr, h)
    }

    #[test]
    fn send_lpr_round_trip() {
        let (addr, h) = fake_lpd(vec![0; 5]);
        let pdf = b"%PDF-1.4\nbody";
        assert_eq!(send_lpr(addr, 42, "日報", pdf), Ok(()));
        let control = lpr_control_file(42, "日報");
        let mut want = lpr_receive_job();
        want.extend(lpr_subcommand(0x02, control.len(), "cfA042alc-cam"));
        want.extend(&control);
        want.push(0);
        want.extend(lpr_subcommand(0x03, pdf.len(), "dfA042alc-cam"));
        want.extend(pdf);
        want.push(0);
        assert_eq!(h.join().unwrap(), want);
    }

    #[test]
    fn send_lpr_reports_the_refusing_stage() {
        let (addr, h) = fake_lpd(vec![1]);
        let e = send_lpr(addr, 1, "x", b"%PDF").unwrap_err();
        assert!(e.contains("受付") && e.contains("0x01"), "{e}");
        h.join().unwrap();
        let (addr, h) = fake_lpd(vec![0, 0, 0, 0, 2]);
        let e = send_lpr(addr, 1, "x", b"%PDF").unwrap_err();
        assert!(e.contains("PDF (data file)") && e.contains("0x02"), "{e}");
        h.join().unwrap();
    }
}
