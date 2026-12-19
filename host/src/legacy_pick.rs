//! 旧アルコール検知機のフォルダを、Windows のフォルダ選択の窓で選んでもらう (0.5.20〜)。
//!
//! - 選ぶだけ。中は読まない・何も保存しない。選んだ場所はログにも失敗の文言にも出さない
//! - 窓はこの PC で 1 つだけ。窓のスレッドが印 (`lock::acquire`) を持ち、窓が閉じたら (プロセスが終わっても) 外れる
//! - 窓は別スレッドで出すので、main は stdin を見続ける。拡張が port を切ったら main が終わり、窓もプロセスごと消える
//! - 時間切れ ([`TIMEOUT`]) は取り消しと同じ答えを返す。拡張が答えを受けて port を切るので、窓も閉じる
//!
//! Windows 7 の 32 ビットでも動くよう `SHBrowseForFolderW` を使う。

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use crate::lock;
use crate::native::Out;

/// 5 分ちょうどにしない: Chrome は 1 件の処理が 5 分を超えた service worker を止めるので、その前に答えを返し切る
const TIMEOUT: Duration = Duration::from_secs(270);

/// 選んだ場所 (取り消しは `None`)
type Picked = Result<Option<String>, String>;

/// 開いている窓
pub struct Pick {
    id: String,
    until: Instant,
    rx: Receiver<Picked>,
}

impl Pick {
    /// 窓を出す。`dir` (空でよい) が在ればそこを開いて始める。出せなければ理由
    pub fn start(id: String, dir: String) -> Result<Pick, String> {
        Self::start_with(id, &lock_path(), Instant::now(), move || show(&dir))
    }

    fn start_with(id: String, lock_path: &Path, now: Instant, show: impl FnOnce() -> Picked + Send + 'static) -> Result<Pick, String> {
        let lock = lock::acquire(lock_path, "フォルダ選択")?.ok_or("フォルダを選ぶ窓がもう開いています。開いている窓で選ぶか、閉じてください")?;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let picked = show();
            // 答えを渡す前に外す (すぐ次を頼まれても塞がっていない)
            drop(lock);
            let _ = tx.send(picked);
        });
        Ok(Pick { id, until: now + TIMEOUT, rx })
    }

    /// 巡ごと: 選び終わった (取り消した・時間切れ) なら答え。答えを返したら終わり
    pub fn poll(&self, now: Instant) -> Option<Out> {
        let id = self.id.clone();
        match self.rx.try_recv() {
            Ok(Ok(dir)) => Some(Out::LegacyAlcPicked { id, dir }),
            Ok(Err(message)) => Some(Out::LegacyAlcError { id, message }),
            Err(TryRecvError::Disconnected) => Some(Out::LegacyAlcError { id, message: "フォルダを選ぶ窓が落ちました".into() }),
            Err(TryRecvError::Empty) => (now >= self.until).then_some(Out::LegacyAlcPicked { id, dir: None }),
        }
    }
}

fn lock_path() -> PathBuf {
    std::env::temp_dir().join("alc-cam-host-legacy-pick.lock")
}

#[cfg(not(windows))]
fn show(_dir: &str) -> Picked {
    Err("フォルダを選ぶ窓は Windows だけで使えます".into())
}

/// 窓を出して、閉じるまで待つ (この間このスレッドのメッセージは窓が回す)
#[cfg(windows)]
fn show(dir: &str) -> Picked {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{LPARAM, MAX_PATH};
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::System::Ole::{OleInitialize, OleUninitialize};
    use windows_sys::Win32::UI::Shell::{
        SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_NONEWFOLDERBUTTON, BIF_RETURNONLYFSDIRS, BROWSEINFOW,
    };

    let wide = |s: &str| s.encode_utf16().filter(|c| *c != 0).chain(std::iter::once(0)).collect::<Vec<u16>>();
    let title = wide("旧検知機のフォルダを選んでください");
    let first = wide(dir);
    let mut name = [0u16; MAX_PATH as usize];
    let mut path = [0u16; MAX_PATH as usize];
    // SAFETY: 渡すポインタ (title・first・name・path) は、この関数の終わりまで動かない。pidl は受け取った 1 回だけ返す。
    // OleInitialize と OleUninitialize は同じスレッドで対にする
    unsafe {
        if OleInitialize(null()) < 0 {
            return Err("フォルダを選ぶ窓を出せません".into());
        }
        let info = BROWSEINFOW {
            hwndOwner: null_mut(),
            pidlRoot: null_mut(),
            pszDisplayName: name.as_mut_ptr(),
            lpszTitle: title.as_ptr(),
            ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_NONEWFOLDERBUTTON,
            lpfn: Some(on_event),
            lParam: if first.len() > 1 { first.as_ptr() as LPARAM } else { 0 },
            iImage: 0,
        };
        let pidl = SHBrowseForFolderW(&info);
        let picked = if pidl.is_null() {
            Ok(None)
        } else {
            let ok = SHGetPathFromIDListW(pidl, path.as_mut_ptr()) != 0;
            CoTaskMemFree(pidl.cast());
            let len = path.iter().position(|c| *c == 0).unwrap_or(path.len());
            if ok && len > 0 {
                Ok(Some(String::from_utf16_lossy(&path[..len])))
            } else {
                Err("選んだ場所はフォルダとして使えません。別のフォルダを選んでください".into())
            }
        };
        OleUninitialize();
        picked
    }
}

/// 窓ができたとき: 画面の真ん中・最前面に出し (host は裏で動くので、そのままでは Chrome の後ろに隠れうる)、`data` の場所を開く
#[cfg(windows)]
unsafe extern "system" fn on_event(
    hwnd: windows_sys::Win32::Foundation::HWND,
    event: u32,
    _: windows_sys::Win32::Foundation::LPARAM,
    data: windows_sys::Win32::Foundation::LPARAM,
) -> i32 {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::Shell::{BFFM_INITIALIZED, BFFM_SETSELECTIONW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, GetWindowRect, PostMessageW, SetForegroundWindow, SetWindowPos, HWND_TOPMOST, SM_CXSCREEN, SM_CYSCREEN, SWP_NOSIZE,
    };
    if event == BFFM_INITIALIZED {
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        GetWindowRect(hwnd, &mut r);
        let x = (GetSystemMetrics(SM_CXSCREEN) - (r.right - r.left)) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - (r.bottom - r.top)) / 2;
        SetWindowPos(hwnd, HWND_TOPMOST, x.max(0), y.max(0), 0, 0, SWP_NOSIZE);
        SetForegroundWindow(hwnd);
        if data != 0 {
            // 窓が出来上がってから開く (Windows 7 では、今すぐだと選ばれても見える所まで動かない)。文字列は show が窓より長く持つ
            PostMessageW(hwnd, BFFM_SETSELECTIONW, 1, data);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_lock(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("alc-cam-host-pick-test-{}-{name}.lock", std::process::id()))
    }

    /// 窓のスレッドの答えを待つ
    fn wait(p: &Pick, now: Instant) -> Out {
        for _ in 0..500 {
            if let Some(m) = p.poll(now) {
                return m;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("答えが来ない");
    }

    #[test]
    fn returns_the_folder_a_cancel_or_an_error() {
        let path = test_lock("answers");
        let now = Instant::now();
        let dir = r"\\server\share\x".to_string();
        for (picked, want) in [
            (Ok(Some(dir.clone())), Out::LegacyAlcPicked { id: "p".into(), dir: Some(dir) }),
            (Ok(None), Out::LegacyAlcPicked { id: "p".into(), dir: None }),
            (Err("x".to_string()), Out::LegacyAlcError { id: "p".into(), message: "x".into() }),
        ] {
            let Ok(p) = Pick::start_with("p".into(), &path, now, move || picked) else { panic!("前の窓は閉じている") };
            assert_eq!(wait(&p, now), want);
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn one_window_at_a_time_and_a_timeout_is_a_cancel() {
        let path = test_lock("one");
        let now = Instant::now();
        let (close, closed) = mpsc::channel::<()>();
        let show = move || {
            let _ = closed.recv();
            Ok(None)
        };
        let Ok(p) = Pick::start_with("a".into(), &path, now, show) else { panic!("1 つ目は出る") };
        assert_eq!(p.poll(now), None);
        let Err(message) = Pick::start_with("b".into(), &path, now, || Ok(None)) else { panic!("2 つ目は断る") };
        assert!(message.contains("もう開いています"));
        // 時間切れ
        assert_eq!(p.poll(now + TIMEOUT - Duration::from_secs(1)), None);
        assert_eq!(p.poll(now + TIMEOUT), Some(Out::LegacyAlcPicked { id: "a".into(), dir: None }));
        // 窓が閉じたら次が出る
        close.send(()).unwrap();
        wait(&p, now);
        assert!(Pick::start_with("c".into(), &path, now, || Ok(None)).is_ok());
        let _ = std::fs::remove_file(path);
    }
}
