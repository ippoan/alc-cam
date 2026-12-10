//! 同じカメラへの RTSP を、この PC (ユーザー) で 1 本に絞る印。リモートポインタを出す host を 1 つに絞る印も同じ形
//! ([`pointer_path`] を [`acquire`] で取る)。
//!
//! service worker が止まって起き直すと、前の host (stdin が閉じて TEARDOWN を書いている最中) が終わる前に
//! 次の host が起動されることがある。次の host はこの印が取れるまで (= 前の host が終わるまで) カメラに繋がない。
//! 印は一時フォルダのファイルの排他ロック (`File::try_lock`)。プロセスが終われば (落ちても) OS が外す。
//! ファイルの名前はカメラの宛先 (host:port とパス) の SHA256 の頭 (資格情報は入れない)。
//! パスまで含めるのは、NVR (IDIS 等) が 1 つの host:port でチャンネルをパス (`/trackID=<n>`) で分けるため。
//! host:port だけだと、同じ NVR の別のカメラを配る 2 本目の host が 1 本目の終わりを待ち続ける。

use std::fs::{File, OpenOptions, TryLockError};
use std::path::PathBuf;

use crate::update::sha256_hex;

/// 持っている間だけ効く。落とすと外れる
pub struct Lock {
    _file: File,
}

pub fn path_for(rtsp_url: &str) -> PathBuf {
    let key = match (cam_rtsp::target(rtsp_url), cam_rtsp::parse_url(rtsp_url)) {
        (Ok((h, p)), Ok(u)) => {
            let rest = &u.uri["rtsp://".len()..];
            let path = rest.find('/').map(|i| &rest[i..]).unwrap_or("/");
            format!("{}:{p}{path}", h.to_ascii_lowercase())
        }
        _ => String::new(),
    };
    std::env::temp_dir().join(format!("alc-cam-host-{}.lock", &sha256_hex(key.as_bytes())[..16]))
}

/// 取れれば `Ok(Some)`、他の host が持っていれば `Ok(None)`。印のファイル自体が扱えなければ Err
/// (呼び手は配信を止めないよう、印なしで進む)
pub fn try_acquire(rtsp_url: &str) -> Result<Option<Lock>, String> {
    acquire(&path_for(rtsp_url), "RTSP")
}

/// リモートポインタを出す印のファイル (PC につき 1 つ。カメラごとに host が動くので、画面に出すのは 1 つの host だけ)。
/// `pointer.rs` が出している間だけ持ち、全員のポインタが消えたら外す
pub fn pointer_path() -> PathBuf {
    std::env::temp_dir().join("alc-cam-host-pointer.lock")
}

/// `path` の排他ロック。取れれば `Ok(Some)`、他のプロセスが持っていれば `Ok(None)`。`what` は文言用
pub fn acquire(path: &std::path::Path, what: &str) -> Result<Option<Lock>, String> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| format!("{what} の印のファイルが開けません ({})", e.kind()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Lock { _file: file })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(format!("{what} の印が取れません ({})", e.kind())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_holder_per_camera() {
        let url = "rtsp://u:p@lock-test.invalid:8554/stream2";
        let first = try_acquire(url).unwrap().expect("1 本目は取れる");
        assert!(try_acquire(url).unwrap().is_none(), "持っている間は 2 本目が取れない");
        // 別のカメラは別の印
        assert!(try_acquire("rtsp://lock-test.invalid:8555/stream2").unwrap().is_some());
        // 同じ NVR (host:port) の別のチャンネル (パス) も別の印
        assert!(try_acquire("rtsp://u:p@lock-test.invalid:8554/trackID=2").unwrap().is_some(), "パスが違えば取れる");
        drop(first);
        assert!(try_acquire(url).unwrap().is_some(), "外したら取れる");
    }

    #[test]
    fn one_pointer_holder_per_pc() {
        // 本物の印 (pointer_path) は動いている host とぶつかるので、同じ作りの別のファイルで確かめる
        let path = std::env::temp_dir().join(format!("alc-cam-host-pointer-test-{}.lock", std::process::id()));
        let first = acquire(&path, "ポインタ").unwrap().expect("1 つ目は取れる");
        assert!(acquire(&path, "ポインタ").unwrap().is_none(), "持っている間は 2 つ目の host が取れない");
        // カメラの印とは別
        assert!(try_acquire("rtsp://pointer-test.invalid:8554/stream2").unwrap().is_some());
        drop(first);
        assert!(acquire(&path, "ポインタ").unwrap().is_some(), "外したら取れる");
        assert_eq!(pointer_path().file_name().unwrap(), "alc-cam-host-pointer.lock");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn path_has_no_credentials() {
        let p = path_for("rtsp://admin:secret@cam.local:554/stream2");
        let s = p.to_string_lossy();
        assert!(!s.contains("secret") && !s.contains("admin") && !s.contains("cam.local"));
        // 資格情報・host の大小が違っても同じ宛先なら同じ印。port の既定 (554) は書いても書かなくても同じ
        assert_eq!(p, path_for("rtsp://other:pw@CAM.local:554/stream2"));
        assert_eq!(p, path_for("rtsp://cam.local/stream2"));
        // パス (NVR のチャンネル) が違えば別の印
        assert_ne!(p, path_for("rtsp://admin:secret@cam.local:554/stream1"));
        assert_ne!(path_for("rtsp://nvr.local:554/trackID=1"), path_for("rtsp://nvr.local:554/trackID=2"));
    }
}
