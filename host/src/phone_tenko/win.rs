//! Windows 10 以降の BLE (WinRT の `Windows.Devices.Bluetooth.Advertisement`): 呼びを出し続けながら受ける。
//! 元は ippoan/ble-presence-pc の `host/src/ble_windows.rs` (スマホでログイン)。直すときは両方を見る。
//! あちらは指定秒だけの 1 回きり、こちらは出し続けて値を差し替える。

use std::sync::{Arc, Mutex};

use windows::core::{Ref, Result as WinResult};
use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementPublisher, BluetoothLEAdvertisementPublisherStatus as PubStatus, BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
    BluetoothLEAdvertisementWatcherStatus as WatchStatus, BluetoothLEManufacturerData, BluetoothLEScanningMode,
};
use windows::Devices::Bluetooth::BluetoothAdapter;
use windows::Devices::Radios::RadioState;
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

use super::{parse_answer, unix_ms, Radio, RadioStatus, Received, COMPANY_ID, OFF};

const NO_BLUETOOTH: &str = "この PC には Bluetooth がありません";

#[derive(Default)]
pub struct Ble {
    publisher: Option<BluetoothLEAdvertisementPublisher>,
    watcher: Option<(BluetoothLEAdvertisementWatcher, i64)>,
    /// Received は WinRT のスレッドプールから来る
    got: Arc<Mutex<Vec<Received>>>,
}

/// この PC で使えるか (無線がオフなだけなら使える)
pub fn supported() -> (bool, Option<String>) {
    match check_adapter() {
        Ok(()) => (true, None),
        Err(e) if e == OFF => (true, Some(e)),
        Err(e) => (false, Some(e)),
    }
}

impl Radio for Ble {
    fn start(&mut self, payload: &[u8]) -> Result<(), String> {
        check_adapter()?;
        // 前の値を先に止める (同時に 1 つしか広告を出せないアダプタがある)
        self.stop_publisher();
        if self.watcher.is_none() {
            self.watcher = Some(start_watcher(Arc::clone(&self.got)).map_err(failed)?);
        }
        self.publisher = Some(start_publisher(payload).map_err(failed)?);
        Ok(())
    }

    fn stop(&mut self) {
        self.stop_publisher();
        if let Some((w, token)) = self.watcher.take() {
            let _ = w.Stop();
            let _ = w.RemoveReceived(token);
        }
    }

    fn status(&self) -> RadioStatus {
        let (Some(p), Some((w, _))) = (&self.publisher, &self.watcher) else {
            return RadioStatus::Down("Bluetooth が動いていません".into());
        };
        let (p, w) = match (p.Status(), w.Status()) {
            (Ok(p), Ok(w)) => (p, w),
            (Err(e), _) | (_, Err(e)) => return RadioStatus::Down(failed(e)),
        };
        // こちらからは止めていないので、Stopped も中断と同じ
        let pub_down = p == PubStatus::Aborted || p == PubStatus::Stopped;
        if pub_down || w == WatchStatus::Aborted || w == WatchStatus::Stopped {
            // オフになった・アダプタが抜けたなら、その文言を優先する
            let what = if pub_down { "ビーコン (BLE の広告) が中断しました" } else { "BLE の受信が中断しました" };
            return RadioStatus::Down(check_adapter().err().unwrap_or_else(|| what.into()));
        }
        if p == PubStatus::Started && w == WatchStatus::Started {
            RadioStatus::On
        } else {
            RadioStatus::Starting
        }
    }

    fn drain(&mut self) -> Vec<Received> {
        std::mem::take(&mut *self.got.lock().unwrap_or_else(|p| p.into_inner()))
    }
}

impl Ble {
    fn stop_publisher(&mut self) {
        if let Some(p) = self.publisher.take() {
            let _ = p.Stop();
        }
    }
}

impl Drop for Ble {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Bluetooth が無い・BLE に対応していない・オフを見分ける
fn check_adapter() -> Result<(), String> {
    // SAFETY: 引数なしの初期化。既に初期化済み (S_FALSE・別の方式) でも WinRT は使えるので結果は見ない
    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    // 既定のアダプタが無い (null) と join は Err になる
    let adapter = BluetoothAdapter::GetDefaultAsync().and_then(|op| op.join()).map_err(|_| NO_BLUETOOTH.to_string())?;
    if !adapter.IsLowEnergySupported().unwrap_or(false) {
        return Err("この PC の Bluetooth は BLE に対応していません".into());
    }
    let radio = adapter.GetRadioAsync().and_then(|op| op.join()).map_err(|_| NO_BLUETOOTH.to_string())?;
    match radio.State() {
        Ok(RadioState::On) => Ok(()),
        Ok(_) => Err(OFF.into()),
        Err(e) => Err(failed(e)),
    }
}

fn failed(e: windows::core::Error) -> String {
    format!("Bluetooth の操作に失敗しました: {e}")
}

fn start_publisher(payload: &[u8]) -> WinResult<BluetoothLEAdvertisementPublisher> {
    let publisher = BluetoothLEAdvertisementPublisher::new()?;
    let md = BluetoothLEManufacturerData::new()?;
    md.SetCompanyId(COMPANY_ID)?;
    md.SetData(&to_buffer(payload)?)?;
    publisher.Advertisement()?.ManufacturerData()?.Append(&md)?;
    publisher.Start()?;
    Ok(publisher)
}

fn start_watcher(sink: Arc<Mutex<Vec<Received>>>) -> WinResult<(BluetoothLEAdvertisementWatcher, i64)> {
    let watcher = BluetoothLEAdvertisementWatcher::new()?;
    watcher.SetScanningMode(BluetoothLEScanningMode::Active)?;
    let handler = TypedEventHandler::<BluetoothLEAdvertisementWatcher, BluetoothLEAdvertisementReceivedEventArgs>::new(move |_, args: Ref<BluetoothLEAdvertisementReceivedEventArgs>| {
        let args = args.ok()?;
        let at_ms = unix_ms();
        let rssi = i32::from(args.RawSignalStrengthInDBm()?);
        let list = args.Advertisement()?.ManufacturerData()?;
        for i in 0..list.Size()? {
            let md = list.GetAt(i)?;
            if let Some(answer) = parse_answer(md.CompanyId()?, &from_buffer(&md.Data()?)?) {
                sink.lock().unwrap_or_else(|p| p.into_inner()).push(Received { answer, rssi, at_ms });
            }
        }
        Ok(())
    });
    let token = watcher.Received(&handler)?;
    watcher.Start()?;
    Ok((watcher, token))
}

fn to_buffer(data: &[u8]) -> WinResult<IBuffer> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(data)?;
    writer.DetachBuffer()
}

fn from_buffer(buf: &IBuffer) -> WinResult<Vec<u8>> {
    let mut v = vec![0u8; buf.Length()? as usize];
    DataReader::FromBuffer(buf)?.ReadBytes(&mut v)?;
    Ok(v)
}
