//! ポインタの窓 (Windows)。専用のスレッドで Win32 のメッセージループを回し、`Draw` をチャネルで受ける。
//!
//! - 見る人 (枠) ごとに 32x32 の窓: `WS_POPUP` + `WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW |
//!   WS_EX_NOACTIVATE` (最前面・半透明・クリックは下の窓へ素通し・タスクバーに出ない・前に出ても入力を奪わない)。
//!   `SetWindowRgn` で丸く切り抜き、その人の色で塗って白い縁を描く。動かすのは `SetWindowPos(SWP_NOACTIVATE)`
//! - クリックは同じ作りの窓をもう 1 枚 (枠ごと) 使い、輪を広げながら薄くして消す (波紋)
//! - 割合 → 画面座標の変換先はプライマリモニター (`MonitorFromPoint` + `GetMonitorInfoW`。毎回引くので解像度の変更に追従する)
//! - 画面のキャプチャから外す (`WDA_EXCLUDEFROMCAPTURE`) ことはしない: 画面共有の見る側にも映ってよい

use std::mem::{size_of, zeroed};
use std::ptr::null;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use cam_pointer::{Rect, COLORS, SLOTS};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CombineRgn, CreateEllipticRgn, CreatePen, CreateSolidBrush, DeleteObject, Ellipse, EndPaint, FillRect, GetMonitorInfoW,
    GetStockObject, MonitorFromPoint, SelectObject, SetWindowRgn, MONITORINFO, MONITOR_DEFAULTTOPRIMARY, NULL_BRUSH, PAINTSTRUCT, PS_SOLID,
    RGN_DIFF,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetWindowLongPtrW, PeekMessageW, RegisterClassW,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, GWLP_USERDATA, HWND_TOPMOST, LWA_ALPHA, MSG,
    PM_REMOVE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::Draw;

/// ポインタの窓の大きさ (物理ピクセル)
const SIZE: i32 = 32;
/// ポインタの不透明度 (0〜255)
const ALPHA: u8 = 230;
/// 波紋: 半径 START → END を DURATION で広げ、不透明度を ALPHA → 0 に。輪の太さは RING
const RIPPLE_START: i32 = 10;
const RIPPLE_END: i32 = 40;
const RIPPLE_RING: i32 = 5;
const RIPPLE_DURATION: Duration = Duration::from_millis(450);
/// 波紋を動かしている間の 1 コマ (約 60fps)。動かしていない間は命令を待つだけ
const TICK: Duration = Duration::from_millis(16);
const IDLE_TICK: Duration = Duration::from_millis(250);
/// GWLP_USERDATA の印: 波紋の窓 (縁を描かずに塗るだけ)
const RIPPLE_FLAG: isize = 1 << 30;

pub fn set_dpi_awareness() {
    // 失敗 (既に設定済み・古い Windows) しても描くことはできる (座標がずれうるだけ)
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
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
    let create = |data: isize| -> HWND {
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                SIZE,
                SIZE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                null(),
            )
        };
        if !hwnd.is_null() {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, data);
                SetLayeredWindowAttributes(hwnd, 0, ALPHA, LWA_ALPHA);
            }
        }
        hwnd
    };

    // 窓は使うときに作る (見る人が出すまで何も無い)
    let mut dots: [HWND; SLOTS] = [std::ptr::null_mut(); SLOTS];
    let mut ripples: [Option<Ripple>; SLOTS] = Default::default();
    loop {
        pump();
        let animating = ripples.iter().flatten().any(|r| r.started.is_some());
        let first = match rx.recv_timeout(if animating { TICK } else { IDLE_TICK }) {
            Ok(d) => Some(d),
            Err(RecvTimeoutError::Timeout) => None,
            // host が終わる (Pointer が落ちた): 窓を全部畳んで終わる
            Err(RecvTimeoutError::Disconnected) => {
                for hwnd in dots.into_iter().chain(ripples.iter().flatten().map(|r| r.hwnd)) {
                    if !hwnd.is_null() {
                        unsafe { DestroyWindow(hwnd) };
                    }
                }
                return;
            }
        };
        for d in first.into_iter().chain(rx.try_iter()) {
            match d {
                Draw::Show { slot, pos } => {
                    let slot = slot % SLOTS;
                    if dots[slot].is_null() {
                        dots[slot] = create(colorref(slot) as isize);
                        if dots[slot].is_null() {
                            continue;
                        }
                        let rgn = unsafe { CreateEllipticRgn(0, 0, SIZE + 1, SIZE + 1) };
                        // 切り抜きの region は窓が持つ (消さない)
                        unsafe { SetWindowRgn(dots[slot], rgn, 1) };
                    }
                    let (x, y) = cam_pointer::to_screen(pos, primary());
                    let flags = SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
                    unsafe { SetWindowPos(dots[slot], HWND_TOPMOST, x - SIZE / 2, y - SIZE / 2, 0, 0, flags) };
                }
                Draw::Click { slot, pos } => {
                    let slot = slot % SLOTS;
                    let r = ripples[slot].get_or_insert_with(|| Ripple {
                        hwnd: create(colorref(slot) as isize | RIPPLE_FLAG),
                        center: (0, 0),
                        started: None,
                    });
                    r.center = cam_pointer::to_screen(pos, primary());
                    r.started = Some(Instant::now());
                }
                Draw::Hide { slot } => {
                    let hwnd = dots[slot % SLOTS];
                    if !hwnd.is_null() {
                        unsafe { ShowWindow(hwnd, SW_HIDE) };
                    }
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

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg != WM_PAINT {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    let mut ps: PAINTSTRUCT = zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc: RECT = zeroed();
    GetClientRect(hwnd, &mut rc);
    // その人の色で全面を塗る (見えるのは region の中だけ)
    let brush = CreateSolidBrush((data & 0xFF_FFFF) as u32);
    FillRect(hdc, &rc, brush);
    DeleteObject(brush);
    // ポインタには白い縁 (暗い画面でも明るい画面でも見える)。波紋は塗るだけ
    if data & RIPPLE_FLAG == 0 {
        let pen = CreatePen(PS_SOLID, 3, 0x00FF_FFFF);
        let old_pen = SelectObject(hdc, pen);
        let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        Ellipse(hdc, 1, 1, rc.right - 1, rc.bottom - 1);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        DeleteObject(pen);
    }
    EndPaint(hwnd, &ps);
    0
}
