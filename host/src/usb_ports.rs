//! この PC につながっている COM ポートと USB の機械を、VID/PID と問題の番号つきで並べる (0.5.34〜。Refs ippoan/alc-app#1324)。
//!
//! - 読むだけ。ポートは開かない。機器の設定にも触らない
//! - 機器の ID の文字列と USB のシリアル番号は返さない (MAC アドレスを含みうる)。文言にも出さない
//! - 見分けの判定はしない。問題の番号は Windows の値のまま返す
//!
//! `serialport::available_ports()` は問題のある機器を飛ばすので使わない。使うのは Windows 7 の PC なので、呼ぶのは Windows 2000 から
//! ある CfgMgr32 の関数だけ (Windows 7 に無い関数を 1 つでも import すると、host 全体が起動しない)。
#![cfg_attr(not(windows), allow(dead_code))]

use crate::native::{Out, UsbPort};
use crate::win_log::hide_macs;

/// 問題の番号が 0 でも並べる USB の機械 (Espressif。Vein Station・Station C6 など)
const VID: &str = "303A";

/// Windows から読んだままの 1 台
struct Device {
    /// `USB\VID_303A&PID_1001&MI_00\…`。後ろにシリアル番号が入るので、外へ出さない
    id: String,
    class: Option<String>,
    /// 表示名。無ければ説明の文
    name: Option<String>,
    /// 0 = 正常。状態を取れなければ `None`
    problem: Option<u32>,
}

/// `usb_ports` の答え
pub fn answer(id: String) -> Out {
    match read() {
        Ok(devices) => Out::UsbPorts { id, ports: devices.iter().filter_map(row).collect() },
        Err(message) => Out::UsbPortsError { id, message },
    }
}

/// 返す 1 行。Ports クラスの全部と、`USB\` の機器のうち VID が 303A のものと正常と言えないもの。ほかは `None`
fn row(d: &Device) -> Option<UsbPort> {
    let (vid, pid) = (hex_after(&d.id, "VID_", 4), hex_after(&d.id, "PID_", 4));
    let usb = d.id.get(..4).is_some_and(|s| s.eq_ignore_ascii_case(r"USB\"));
    let ports = d.class.as_deref().is_some_and(|c| c.eq_ignore_ascii_case("Ports"));
    // 記述子が読めない機械は元の VID でなく 0000 で出るので、正常でないものは VID を問わず返す
    if !ports && !(usb && (vid.as_deref() == Some(VID) || d.problem != Some(0))) {
        return None;
    }
    let name = d.name.as_deref().unwrap_or_default();
    Some(UsbPort { port: com_port(name), vid, pid, interface: hex_after(&d.id, "MI_", 2), name: hide_macs(name), problem: d.problem })
}

/// 機器の ID の 2 つめの区切り (`VID_303A&PID_1001&MI_00`・`VID_0403+PID_6001+…`) の、`key` に続くちょうど `len` 桁の 16 進 (大文字)
fn hex_after(id: &str, key: &str, len: usize) -> Option<String> {
    // 3 つめ (シリアル番号) は見ない
    let part = id.split('\\').nth(1)?.to_ascii_uppercase();
    let value = part.split(['&', '+']).find_map(|s| s.strip_prefix(key))?;
    (value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())).then(|| value.to_string())
}

/// 表示名の `(COM5)` の `COM5`
fn com_port(name: &str) -> Option<String> {
    let (number, _) = name[name.rfind("(COM")? + 4..].split_once(')')?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then(|| format!("COM{number}"))
}

// ---- 読む ----

#[cfg(not(windows))]
fn read() -> Result<Vec<Device>, String> {
    Err("つながっている機械は Windows でだけ調べられます".into())
}

#[cfg(windows)]
use win::read;

#[cfg(windows)]
mod win {
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_DevNode_Registry_PropertyW, CM_Get_DevNode_Status, CM_Get_Device_ID_ListW, CM_Get_Device_ID_List_SizeW, CM_Locate_DevNodeW,
        CM_DRP_CLASS, CM_DRP_DEVICEDESC, CM_DRP_FRIENDLYNAME, CM_GETIDLIST_FILTER_NONE, CM_GETIDLIST_FILTER_PRESENT, CM_LOCATE_DEVNODE_NORMAL,
        CONFIGRET, CR_BUFFER_SMALL, CR_NO_SUCH_DEVNODE, CR_NO_SUCH_VALUE, CR_SUCCESS, DN_HAS_PROBLEM,
    };

    use super::Device;

    /// 今つながっている機器の全部。1 台でも調べられなければ、欠けた一覧を返さずに失敗にする
    pub fn read() -> Result<Vec<Device>, String> {
        // PRESENT だけで頼めない Windows なら全部を受ける (つながっていない機器は、下の CM_Locate_DevNodeW が見つけない)
        let ids = ids(CM_GETIDLIST_FILTER_PRESENT).or_else(|_| ids(CM_GETIDLIST_FILTER_NONE)).map_err(failed)?;
        let mut devices = Vec::new();
        for id in ids.split_inclusive(|&c| c == 0).filter(|id| id.len() > 1 && id.ends_with(&[0])) {
            match device(id) {
                Ok(d) => devices.push(d),
                // 調べている間に抜けた
                Err(CR_NO_SUCH_DEVNODE) => {}
                Err(e) => return Err(failed(e)),
            }
        }
        Ok(devices)
    }

    fn failed(e: CONFIGRET) -> String {
        format!("つながっている機械を調べられません (エラー {e})")
    }

    /// 機器の ID の並び (どれも 0 で終わる)
    fn ids(flags: u32) -> Result<Vec<u16>, CONFIGRET> {
        // 長さを聞いてから読むまでに増えたら、聞き直す
        for _ in 0..5 {
            let mut len = 0u32;
            // SAFETY: len は書き込み先。絞る文字列は渡さない
            check(unsafe { CM_Get_Device_ID_List_SizeW(&mut len, null(), flags) })?;
            let mut buf = vec![0u16; len as usize];
            // SAFETY: buf の長さ (文字) を渡していて、それを超えて書かれない
            match unsafe { CM_Get_Device_ID_ListW(null(), buf.as_mut_ptr(), len, flags) } {
                CR_BUFFER_SMALL => continue,
                r => return check(r).map(|()| buf),
            }
        }
        Err(CR_BUFFER_SMALL)
    }

    /// `id` は 0 で終わる
    fn device(id: &[u16]) -> Result<Device, CONFIGRET> {
        let mut node = 0u32;
        // SAFETY: id は 0 で終わる UTF-16 で、呼び出しの間は生きている
        check(unsafe { CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) })?;
        let (mut status, mut number) = (0u32, 0u32);
        // SAFETY: どちらも書き込み先
        let problem = match unsafe { CM_Get_DevNode_Status(&mut status, &mut number, node, 0) } {
            // number は DN_HAS_PROBLEM のときだけ意味がある
            CR_SUCCESS => Some(if status & DN_HAS_PROBLEM != 0 { number } else { 0 }),
            CR_NO_SUCH_DEVNODE => return Err(CR_NO_SUCH_DEVNODE),
            _ => None,
        };
        let name = match property(node, CM_DRP_FRIENDLYNAME)? {
            None => property(node, CM_DRP_DEVICEDESC)?,
            name => name,
        };
        Ok(Device { id: String::from_utf16_lossy(&id[..id.len() - 1]), class: property(node, CM_DRP_CLASS)?, name, problem })
    }

    /// 文字列の値。無い・空なら `None`
    fn property(node: u32, key: u32) -> Result<Option<String>, CONFIGRET> {
        let mut buf = vec![0u16; 256];
        loop {
            let mut bytes = (buf.len() * 2) as u32;
            // SAFETY: buf の長さ (バイト) を渡していて、それを超えて書かれない
            match unsafe { CM_Get_DevNode_Registry_PropertyW(node, key, null_mut(), buf.as_mut_ptr().cast(), &mut bytes, 0) } {
                CR_NO_SUCH_VALUE => return Ok(None),
                // 要る長さが返るとは限らないので、倍ずつ広げる
                CR_BUFFER_SMALL if buf.len() < 32 * 1024 => buf.resize(buf.len() * 2, 0),
                r => {
                    check(r)?;
                    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                    return Ok(Some(String::from_utf16_lossy(&buf[..end])).filter(|s| !s.is_empty()));
                }
            }
        }
    }

    fn check(r: CONFIGRET) -> Result<(), CONFIGRET> {
        if r == CR_SUCCESS {
            Ok(())
        } else {
            Err(r)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, class: &str, name: &str, problem: Option<u32>) -> Device {
        let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
        Device { id: id.into(), class: some(class), name: some(name), problem }
    }

    fn port(port: Option<&str>, ids: [Option<&str>; 3], name: &str, problem: Option<u32>) -> Option<UsbPort> {
        let own = |s: Option<&str>| s.map(str::to_string);
        let [vid, pid, interface] = ids.map(own);
        Some(UsbPort { port: own(port), vid, pid, interface, name: name.into(), problem })
    }

    #[test]
    fn com_ports() {
        let d = device(r"USB\VID_303A&PID_1001&MI_00\6&1A2B3C4D&0&0000", "Ports", "USB シリアル デバイス (COM5)", Some(0));
        assert_eq!(row(&d), port(Some("COM5"), [Some("303A"), Some("1001"), Some("00")], "USB シリアル デバイス (COM5)", Some(0)));
        // FTDI は + でつなぎ、シリアル番号も同じ区切りに入る
        let d = device(r"FTDIBUS\VID_0403+PID_6001+ABCDEFGHA\0000", "Ports", "USB Serial Port (COM12)", Some(10));
        assert_eq!(row(&d), port(Some("COM12"), [Some("0403"), Some("6001"), None], "USB Serial Port (COM12)", Some(10)));
        // USB でない COM と、COM の付かない Ports
        let d = device(r"ACPI\PNP0501\1", "PORTS", "通信ポート (COM1)", None);
        assert_eq!(row(&d), port(Some("COM1"), [None; 3], "通信ポート (COM1)", None));
        let d = device(r"ACPI\PNP0400\1", "Ports", "プリンター ポート (LPT1)", Some(0));
        assert_eq!(row(&d), port(None, [None; 3], "プリンター ポート (LPT1)", Some(0)));
    }

    #[test]
    fn usb_devices() {
        // 303A は正常でも、COM が無くても返す。小文字の ID も大文字にそろえる
        let d = device(r"usb\vid_303a&pid_1001&mi_02\6&1a2b3c4d&0&0002", "", "USB JTAG/serial debug unit", Some(28));
        assert_eq!(row(&d), port(None, [Some("303A"), Some("1001"), Some("02")], "USB JTAG/serial debug unit", Some(28)));
        assert!(row(&device(r"USB\VID_303A&PID_1001\x", "USB", "", Some(0))).is_some());
        // 記述子が読めない機械と、状態を取れない機械
        let d = device(r"USB\VID_0000&PID_0000\5&1A2B3C4D&0&2", "USB", "不明なデバイス", Some(43));
        assert_eq!(row(&d), port(None, [Some("0000"), Some("0000"), None], "不明なデバイス", Some(43)));
        assert_eq!(row(&device(r"USB\ROOT_HUB20\x", "USB", "", None)), port(None, [None; 3], "", None));
        // ほかの正常な USB と、USB でない機器は返さない
        assert_eq!(row(&device(r"USB\VID_046D&PID_C31C\x", "USB", "USB 入力デバイス", Some(0))), None);
        assert_eq!(row(&device(r"PCI\VEN_8086&DEV_0000\x", "", "", Some(28))), None);
        assert_eq!(row(&device(r"HTREE\ROOT\0", "", "", Some(0))), None);
    }

    #[test]
    fn serial_never_leaves() {
        let d = device(r"USB\VID_303A&PID_1001\00:11:22:33:44:55", "Ports", "Station 00:11:22:33:44:55 (COM5)", Some(0));
        let ports = vec![row(&d).unwrap()];
        assert_eq!(ports[0].name, "Station *** (COM5)");
        assert_eq!(ports[0].port.as_deref(), Some("COM5"));
        let mut out = Vec::new();
        crate::native::write(&mut out, &Out::UsbPorts { id: "u1".into(), ports }).unwrap();
        assert!(!String::from_utf8_lossy(&out).contains("00:11"));
    }

    #[test]
    fn hex_and_com() {
        // シリアル番号の中は見ない。桁が違うものは取らない
        assert_eq!(hex_after(r"USB\ROOT_HUB\VID_303A&PID_1001", "VID_", 4), None);
        assert_eq!(hex_after(r"USB\VID_303&PID_10011", "VID_", 4), None);
        assert_eq!(hex_after(r"USB\VID_303&PID_10011", "PID_", 4), None);
        assert_eq!(hex_after("USB", "VID_", 4), None);
        for name in ["", "COM5", "x (COM)", "x (COM5", "x (COMx)"] {
            assert_eq!(com_port(name), None, "{name}");
        }
        assert_eq!(com_port("a (COM1) b (COM23)").as_deref(), Some("COM23"));
    }

    #[cfg(not(windows))]
    #[test]
    fn only_on_windows() {
        assert!(matches!(answer("u1".into()), Out::UsbPortsError { id, .. } if id == "u1"));
    }
}
