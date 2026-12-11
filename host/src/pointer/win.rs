//! カーソルを動かす・押す・波紋 (Windows)。専用のスレッドで Win32 のメッセージループを回し、`Draw` をチャネルで受ける。
//!
//! - カーソル: `SendInput` の絶対座標の移動 (タッチで隠れたカーソルも表に出る) + `SetCursorPos` で本物のカーソルを動かす。
//!   押すのは `SendInput` (左ボタンの down → up)
//! - 波紋: 押した所に、送り手の色の輪を広げながら薄くして消す窓を出す。`WS_POPUP` + `WS_EX_TOPMOST | WS_EX_LAYERED |
//!   WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE` (最前面・半透明・クリックは下の窓へ素通し・タスクバーに出ない・
//!   入力を奪わない)。`SetWindowRgn` で輪の形に切り抜き、`SetWindowPos(SWP_NOACTIVATE)` で広げる
//! - 割合 → 画面座標の変換先はプライマリモニター (`MonitorFromPoint` + `GetMonitorInfoW`。毎回引くので解像度の変更に追従する)。
//!   座標は物理ピクセル (起動時に Per-Monitor v2)
//! - 画面のキャプチャから外す (`WDA_EXCLUDEFROMCAPTURE`) ことはしない: 画面共有の見る側にも波紋が映る

use std::mem::{size_of, zeroed};
use std::ptr::null;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use cam_pointer::{Pos, Rect, COLORS, SLOTS};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CombineRgn, CreateEllipticRgn, CreateSolidBrush, DeleteObject, EndPaint, FillRect, GetMonitorInfoW, MonitorFromPoint,
    SetWindowRgn, MONITORINFO, MONITOR_DEFAULTTOPRIMARY, PAINTSTRUCT, RGN_DIFF,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetSystemMetrics, GetWindowLongPtrW, PeekMessageW,
    RegisterClassW, SetCursorPos, SetLayeredWindowAttributes, SetProcessDPIAware, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    TranslateMessage, GWLP_USERDATA, HWND_TOPMOST, LWA_ALPHA, MSG, PM_REMOVE, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::Draw;

/// 波紋の不透明度の始め (0〜255)
const ALPHA: u8 = 230;
/// 波紋: 半径 START → END を DURATION で広げ、不透明度を ALPHA → 0 に。輪の太さは RING
const RIPPLE_START: i32 = 10;
const RIPPLE_END: i32 = 40;
const RIPPLE_RING: i32 = 5;
const RIPPLE_DURATION: Duration = Duration::from_millis(450);
/// 波紋を動かしている間の 1 コマ (約 60fps)。動かしていない間は命令を待つだけ
const TICK: Duration = Duration::from_millis(16);
const IDLE_TICK: Duration = Duration::from_millis(250);

/// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` (ハンドルの値 -4)
const PER_MONITOR_AWARE_V2: isize = -4;

pub fn set_dpi_awareness() {
    // Per-Monitor v2 の `SetProcessDpiAwarenessContext` は Windows 10 (1703〜) にしか無い。直に import すると Windows 7 では
    // exe が起動しない (関数が見つからない) ので名前で引き、無ければ `SetProcessDPIAware` (Vista〜、プライマリモニターの DPI)。
    // 失敗 (既に設定済み) しても動かせる (座標がずれうるだけ)
    let user32 = wide("user32.dll");
    unsafe {
        let module = GetModuleHandleW(user32.as_ptr());
        let f = if module.is_null() { None } else { GetProcAddress(module, c"SetProcessDpiAwarenessContext".as_ptr().cast()) };
        match f {
            Some(f) => {
                let f: unsafe extern "system" fn(isize) -> i32 = std::mem::transmute(f);
                f(PER_MONITOR_AWARE_V2);
            }
            None => {
                SetProcessDPIAware();
            }
        }
    }
}

pub fn spawn() -> Option<Sender<Draw>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new().name("pointer".into()).spawn(move || run(rx)).ok()?;
    Some(tx)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn colorref(slot: usize) -> u32 {
    let (r, g, b) = COLORS[slot % SLOTS];
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

struct Ripple {
    hwnd: HWND,
    center: (i32, i32),
    started: Option<Instant>,
}

/// プライマリモニター上の位置へ本物のカーソルを動かす。
///
/// まず `SendInput` の絶対座標の移動 (マウスを動かしたのと同じ入力) で動かす。タッチパネルの PC では、最後の操作が
/// タッチだと Windows がカーソルを隠し、`SetCursorPos` だけでは隠れたまま動く (画面共有にも映らない)。マウスの入力が
/// 来るとカーソルが表に出る。絶対座標は 0..65535 に丸めるので、最後に `SetCursorPos` で画素ぴったりに合わせる
fn move_cursor(pos: Pos) {
    let (x, y) = cam_pointer::to_screen(pos, primary());
    let (dx, dy) = cam_pointer::to_absolute((x, y), virtual_desktop());
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        SendInput(1, &input, size_of::<INPUT>() as i32);
        SetCursorPos(x, y);
    }
}

/// 仮想画面 (全モニターを囲む矩形。物理ピクセル)
fn virtual_desktop() -> Rect {
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        Rect { left, top, right: left + GetSystemMetrics(SM_CXVIRTUALSCREEN), bottom: top + GetSystemMetrics(SM_CYVIRTUALSCREEN) }
    }
}

/// 今のカーソルの位置で左クリック (down → up)
fn left_click() {
    let input = |flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    let inputs = [input(MOUSEEVENTF_LEFTDOWN), input(MOUSEEVENTF_LEFTUP)];
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
}

fn run(rx: Receiver<Draw>) {
    let class = wide("AlcCamPointer");
    let title = wide("alc-cam pointer");
    let hinst = unsafe { GetModuleHandleW(null()) };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        lpszClassName: class.as_ptr(),
        // 背景は塗らない (WM_PAINT で全部塗る)
        ..unsafe { zeroed() }
    };
    unsafe { RegisterClassW(&wc) };
    let create = |color: u32| -> HWND {
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                null(),
            )
        };
        if !hwnd.is_null() {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, color as _);
                SetLayeredWindowAttributes(hwnd, 0, ALPHA, LWA_ALPHA);
            }
        }
        hwnd
    };

    // 波紋の窓は送り手 (枠) ごとに、使うときに作る
    let mut ripples: [Option<Ripple>; SLOTS] = Default::default();
    loop {
        pump();
        let animating = ripples.iter().flatten().any(|r| r.started.is_some());
        let first = match rx.recv_timeout(if animating { TICK } else { IDLE_TICK }) {
            Ok(d) => Some(d),
            Err(RecvTimeoutError::Timeout) => None,
            // host が終わる (Pointer が落ちた): 窓を全部畳んで終わる
            Err(RecvTimeoutError::Disconnected) => {
                for r in ripples.iter().flatten().filter(|r| !r.hwnd.is_null()) {
                    unsafe { DestroyWindow(r.hwnd) };
                }
                return;
            }
        };
        for d in first.into_iter().chain(rx.try_iter()) {
            match d {
                Draw::Cursor { pos } => move_cursor(pos),
                Draw::Press { pos } => {
                    move_cursor(pos);
                    left_click();
                }
                Draw::Ripple { slot, pos } => {
                    let slot = slot % SLOTS;
                    let r = ripples[slot].get_or_insert_with(|| Ripple { hwnd: create(colorref(slot)), center: (0, 0), started: None });
                    r.center = cam_pointer::to_screen(pos, primary());
                    r.started = Some(Instant::now());
                }
            }
        }
        for r in ripples.iter_mut().flatten() {
            animate(r);
        }
    }
}

/// 溜まっている窓のメッセージを全部捌く (WM_PAINT 等)
fn pump() {
    let mut msg: MSG = unsafe { zeroed() };
    while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// 波紋を 1 コマ進める。終わったら隠す
fn animate(r: &mut Ripple) {
    let Some(started) = r.started else { return };
    if r.hwnd.is_null() {
        r.started = None;
        return;
    }
    let t = started.elapsed().as_secs_f32() / RIPPLE_DURATION.as_secs_f32();
    if t >= 1.0 {
        r.started = None;
        unsafe { ShowWindow(r.hwnd, SW_HIDE) };
        return;
    }
    let radius = RIPPLE_START + ((RIPPLE_END - RIPPLE_START) as f32 * t) as i32;
    let d = radius * 2;
    unsafe {
        // 輪: 外の円から内の円を抜く
        let outer = CreateEllipticRgn(0, 0, d + 1, d + 1);
        let inner = CreateEllipticRgn(RIPPLE_RING, RIPPLE_RING, d + 1 - RIPPLE_RING, d + 1 - RIPPLE_RING);
        CombineRgn(outer, outer, inner, RGN_DIFF);
        DeleteObject(inner);
        SetWindowPos(r.hwnd, HWND_TOPMOST, r.center.0 - radius, r.center.1 - radius, d, d, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        // 切り抜きの region は窓が持つ (消さない)
        SetWindowRgn(r.hwnd, outer, 1);
        SetLayeredWindowAttributes(r.hwnd, 0, (ALPHA as f32 * (1.0 - t)) as u8, LWA_ALPHA);
    }
}

/// プライマリモニターの矩形 (物理ピクセル)。引けなければ 0,0 からの 1920x1080
fn primary() -> Rect {
    unsafe {
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi: MONITORINFO = zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut mi) == 0 {
            return Rect { left: 0, top: 0, right: 1920, bottom: 1080 };
        }
        let r = mi.rcMonitor;
        Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
    }
}

/// 波紋の窓: 送り手の色で全面を塗る (見えるのは輪の region の中だけ)
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg != WM_PAINT {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let color = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
    let mut ps: PAINTSTRUCT = zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc: RECT = zeroed();
    GetClientRect(hwnd, &mut rc);
    let brush = CreateSolidBrush(color);
    FillRect(hdc, &rc, brush);
    DeleteObject(brush);
    EndPaint(hwnd, &ps);
    0
}
