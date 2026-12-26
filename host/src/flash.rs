//! USB の端末のファームの書き直し (0.5.29〜。拡張の `flash_device`)。中身が空の端末や、書き込みの途中で切れた端末は、
//! 起動に失敗して USB のポートが数秒ごとに消えたり出たりし、ブラウザ (Web Serial) からは書けない。host が直接書く。
//!
//! - 書くのは [`Target`] の表の端末だけ。ファームは alc-app-s3 の GitHub Pages の公開中の物だけで、画面から URL は受けない
//! - ブートローダーと区画表 (`boot`、0x0〜) と、アプリ (`main`、0x10000〜) だけを書く。間の NVS (0x9000〜0xFFFF = 端末の鍵・
//!   血圧計の登録) には触らないので、書き直しても残る。配布ページの書き込みと同じ分け方
//! - 書く前にチップの種類を確かめ、違えば書かずに再起動だけさせる (警告デバイス等も USB の番号は同じ)
//! - ポートが消えている瞬間に当たると開けないので、[`CONNECT_FOR`] の間は探し直して開き直す

use std::io::Read;
use std::thread;
use std::time::{Duration, Instant};

use espflash::connection::{Connection, ResetAfterOperation, ResetBeforeOperation};
use espflash::flasher::Flasher;
use espflash::image_format::Segment;
use espflash::target::{Chip, DefaultProgressCallback};
use espflash::Error;
use serialport::{FlowControl, SerialPortType, UsbPortInfo};

use crate::native::Out;

/// Espressif のチップに内蔵の USB Serial/JTAG (C6 も S3 も同じ番号)
const USB_ID: (u16, u16) = (0x303A, 0x1001);
/// アプリの置き場所 (alc-app-s3 の partitions.csv の otadata)。その手前の NVS は書かない
const MAIN_ADDR: u32 = 0x10000;
/// NVS の始まり。`boot` はここまで
const NVS_ADDR: usize = 0x9000;
/// `main` の上限 (8 MB の残り)
const MAIN_MAX: usize = 0x80_0000 - MAIN_ADDR as usize;
/// `main` の中の、アプリのイメージの始まり (otadata の後ろ)
const APP_IN_MAIN: usize = 0x10000;
/// イメージの先頭の印
const MAGIC: u8 = 0xE9;
/// 端末を探して、つながるまで
const CONNECT_FOR: Duration = Duration::from_secs(40);
const RETRY_EVERY: Duration = Duration::from_millis(300);
const DOWNLOAD_FOR: Duration = Duration::from_secs(60);

/// 書ける端末
#[derive(Debug, PartialEq)]
struct Target {
    name: &'static str,
    chip: Chip,
    boot: &'static str,
    main: &'static str,
}

const TARGETS: &[Target] = &[Target {
    name: "station-c6",
    chip: Chip::Esp32c6,
    boot: "https://ippoan.github.io/alc-app-s3/firmware/alc-hub-c6-station-boot.bin",
    main: "https://ippoan.github.io/alc-app-s3/firmware/alc-hub-c6-station-main.bin",
}];

/// 書けなかった理由。`devices` は、端末が 2 台以上あって選べなかったときの一覧 (USB のシリアル番号)
#[derive(Debug, Default, PartialEq)]
struct Failure {
    message: String,
    devices: Vec<String>,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self { message, devices: Vec::new() }
    }
}

/// `flash_device` の答え。`serial` は 2 台以上あるときに選ぶ USB のシリアル番号
pub fn answer(id: String, target: &str, serial: Option<&str>) -> Out {
    match flash(target, serial) {
        Ok(serial) => Out::FlashDone { id, serial },
        Err(Failure { message, devices }) => Out::FlashError { id, message, devices },
    }
}

fn flash(target: &str, serial: Option<&str>) -> Result<String, Failure> {
    let target = TARGETS.iter().find(|t| t.name == target).ok_or_else(|| "この端末の書き直しには対応していません".to_string())?;
    let boot = download(target.boot, NVS_ADDR)?;
    let main = download(target.main, MAIN_MAX)?;
    check_images(&boot, &main)?;

    let (mut flasher, serial) = connect(target.chip, serial)?;
    flasher
        .write_bins_to_flash(
            &[Segment::new(0, &boot), Segment::new(MAIN_ADDR, &main)],
            &mut DefaultProgressCallback,
        )
        .map_err(|e| format!("書き込みの途中で失敗しました。USB を挿し直して、もう一度やり直してください ({e})"))?;
    // 起動し直させる。失敗しても書き込みは済んでいるので、挿し直せば動く
    let _ = flasher.connection().reset();
    Ok(serial)
}

/// 取ったファームの形。途中で切れた物・別の物 (404 のページ等) を書かない
fn check_images(boot: &[u8], main: &[u8]) -> Result<(), String> {
    if boot.len() != NVS_ADDR || boot[0] != MAGIC || main.get(APP_IN_MAIN) != Some(&MAGIC) {
        return Err("配布中のファームの形が違うので、書き込みをやめました".into());
    }
    Ok(())
}

fn download(url: &str, limit: usize) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .https_only(true)
        .timeout_global(Some(DOWNLOAD_FOR))
        .user_agent(concat!("alc-cam-host/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let mut buf = Vec::new();
    agent
        .get(url)
        .call()
        .map_err(|e| format!("ファームを取れませんでした。ネットワークを確かめてください ({e})"))?
        .body_mut()
        .as_reader()
        .take(limit as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("ファームの受信に失敗しました ({e})"))?;
    if buf.len() > limit {
        return Err("配布中のファームが大きすぎるので、書き込みをやめました".into());
    }
    Ok(buf)
}

/// つながっている端末 (ポート名, USB の情報)
fn devices() -> Vec<(String, UsbPortInfo)> {
    serialport::available_ports()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| match p.port_type {
            SerialPortType::UsbPort(u) if (u.vid, u.pid) == USB_ID => Some((p.port_name, u)),
            _ => None,
        })
        .collect()
}

/// どの端末に書くか。まだ見えていなければ `Ok(None)`
fn choose(found: Vec<(String, UsbPortInfo)>, serial: Option<&str>) -> Result<Option<(String, UsbPortInfo)>, Failure> {
    let id = |u: &UsbPortInfo| u.serial_number.clone().unwrap_or_default();
    if let Some(want) = serial {
        return Ok(found.into_iter().find(|(_, u)| id(u).eq_ignore_ascii_case(want)));
    }
    if found.len() > 1 {
        return Err(Failure {
            message: "USB の端末が 2 台以上つながっています。書き直す端末を選ぶか、ほかの端末を抜いてください".into(),
            devices: found.iter().map(|(_, u)| id(u)).collect(),
        });
    }
    Ok(found.into_iter().next())
}

/// 端末を書き込みモードにしてつなぐ。返すのは、つないだ物とその USB のシリアル番号
fn connect(chip: Chip, serial: Option<&str>) -> Result<(Flasher, String), Failure> {
    let until = Instant::now() + CONNECT_FOR;
    // 1 台に決まったら、探し直しても同じ端末だけを使う (途中で別の端末が挿さっても移らない)
    let mut serial = serial.map(str::to_string);
    let mut last = "端末が見つかりません。PC 側の USB の口につないでいるか確かめてください".to_string();
    loop {
        if let Some((name, usb)) = choose(devices(), serial.as_deref())? {
            let found = usb.serial_number.clone().unwrap_or_default();
            if !found.is_empty() {
                serial = Some(found.clone());
            }
            match open(&name, usb, chip) {
                Ok(flasher) => return Ok((flasher, found)),
                Err(Attempt::Stop(message)) => return Err(message.into()),
                Err(Attempt::Retry(message)) => last = message,
            }
        }
        if Instant::now() >= until {
            return Err(last.into());
        }
        thread::sleep(RETRY_EVERY);
    }
}

enum Attempt {
    Retry(String),
    Stop(String),
}

fn open(name: &str, usb: UsbPortInfo, chip: Chip) -> Result<Flasher, Attempt> {
    let port = serialport::new(name, 115_200).flow_control(FlowControl::None).open_native().map_err(|e| {
        Attempt::Retry(format!("端末のポートを開けません。点呼の画面など、端末を使っている画面を閉じてください ({e})"))
    })?;
    let connection = Connection::new(port, usb, ResetAfterOperation::HardReset, ResetBeforeOperation::DefaultReset, 115_200);
    // stub を使い、書いた後に端末の中で照合する。同じ中身でも飛ばさない (壊れた所だけが残るのを避ける)
    Flasher::try_connect(connection, true, true, false, Some(chip), None).map_err(|failed| {
        let (e, mut connection) = *failed;
        match e {
            Error::ChipMismatch(want, got) => {
                let _ = connection.reset();
                Attempt::Stop(format!("つながっているのは別の種類の端末です (対象は {want}、これは {got})。書き込んでいません"))
            }
            e => Attempt::Retry(format!("端末と通信できません。USB を挿し直して、もう一度やり直してください ({e})")),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(port: &str, serial: &str) -> (String, UsbPortInfo) {
        let usb = UsbPortInfo { vid: USB_ID.0, pid: USB_ID.1, serial_number: Some(serial.into()), manufacturer: None, product: None };
        (port.into(), usb)
    }

    #[test]
    fn firmware_comes_only_from_the_public_pages() {
        for t in TARGETS {
            for url in [t.boot, t.main] {
                assert!(url.starts_with("https://ippoan.github.io/alc-app-s3/firmware/"), "{url}");
            }
        }
    }

    #[test]
    fn unknown_target_is_refused_before_anything() {
        let Out::FlashError { id, message, devices } = answer("a".into(), "https://example.com/x.bin", None) else { panic!() };
        assert_eq!((id.as_str(), message.as_str(), devices.len()), ("a", "この端末の書き直しには対応していません", 0));
    }

    #[test]
    fn images_are_checked_before_writing() {
        let mut boot = vec![0xFF; NVS_ADDR];
        let mut main = vec![0xFF; APP_IN_MAIN + 1];
        assert!(check_images(&boot, &main).is_err());
        boot[0] = MAGIC;
        assert!(check_images(&boot, &main).is_err());
        main[APP_IN_MAIN] = MAGIC;
        assert!(check_images(&boot, &main).is_ok());
        // 途中で切れた boot・main、長すぎて NVS にかかる boot
        assert!(check_images(&boot[..100], &main).is_err());
        assert!(check_images(&boot, &main[..APP_IN_MAIN]).is_err());
        boot.push(0);
        assert!(check_images(&boot, &main).is_err());
    }

    #[test]
    fn picks_the_only_device_or_the_named_one() {
        let (a, b) = (device("COM3", "84:C7:BB:00:00:01"), device("COM4", "84:C7:BB:00:00:02"));
        assert_eq!(choose(vec![], None), Ok(None));
        assert_eq!(choose(vec![a.clone()], None), Ok(Some(a.clone())));
        assert_eq!(choose(vec![a.clone(), b.clone()], Some("84:c7:bb:00:00:02")), Ok(Some(b.clone())));
        // 選んだ端末が見えない間は、ほかの端末に移らない
        assert_eq!(choose(vec![a.clone()], Some("84:C7:BB:00:00:02")), Ok(None));
        let several = choose(vec![a, b], None).unwrap_err();
        assert_eq!(several.devices, ["84:C7:BB:00:00:01", "84:C7:BB:00:00:02"]);
    }

    /// 本物の端末に書く (つないだ人だけが手で動かす): `FLASH_SERIAL=<USB のシリアル番号> cargo test -p alc-cam-host -- --ignored flash_real`
    #[test]
    #[ignore]
    fn flash_real_device() {
        let serial = std::env::var("FLASH_SERIAL").expect("FLASH_SERIAL");
        assert_eq!(flash("station-c6", Some(&serial)), Ok(serial));
    }
}
