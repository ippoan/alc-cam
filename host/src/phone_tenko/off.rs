//! BLE を持たない host (Windows 7 向けの 32 ビット `i686-win7-windows-msvc` と、Windows 以外): いつも「使えません」。

use super::{Radio, RadioStatus, Received};

const UNSUPPORTED: &str = "この PC の host では携帯で点呼は使えません (64 ビットの Windows 10 以降だけ)";

#[derive(Default)]
pub struct Ble;

pub fn supported() -> (bool, Option<String>) {
    (false, Some(UNSUPPORTED.into()))
}

impl Radio for Ble {
    fn start(&mut self, _payload: &[u8]) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    fn stop(&mut self) {}

    fn status(&self) -> RadioStatus {
        RadioStatus::Down(UNSUPPORTED.into())
    }

    fn drain(&mut self) -> Vec<Received> {
        Vec::new()
    }
}
