//! 拠点 PC の画面共有を見ている管理者のマウスで、この PC の**本物のカーソルを動かし、左クリックする** (0.5.3〜)。
//!
//! 道筋: 管理者の画面 (alc-app の画面共有) → 画面共有のデータチャネル → この PC の画面共有のアプリ → 同じ PC の alc の画面 →
//! 拡張 (`cam_pointer`) → host の stdin の `pointer` → ここ。中身は `{"t":"move"|"click","x","y"}` / `{"t":"hide"}`
//! (`cam_pointer::parse`。割合は共有している画面 = プライマリモニターに対する 0..1)。
//!
//! - move: カーソルをそこへ動かす (`SetCursorPos`)。30Hz に間引く (`cam_pointer::Board`)
//! - click: そこへ動かして左クリック (`SendInput`)。押した所に送り手の色の波紋を 1 回出す (押したことが相手にも分かる)
//! - hide・3 秒 move が無い: 何もしない (カーソルはそのまま。この PC の人がそのまま使える)
//! - この PC の人のマウス・クリックはいつもどおり効く (カーソルは 1 つなので、管理者が動かした瞬間はそちらへ飛ぶ)。
//!   波紋の窓はクリックを素通しにし (`WS_EX_TRANSPARENT`)、入力を奪わない
//! - 動かすのは Windows だけ (`win.rs`)。他の OS はログだけ (e2e はこれを見る)
//! - 1 台の PC でカメラごとに host が動くので、動かすのは 1 つの host だけ。動かしている間だけ印 (`lock::pointer_path`、
//!   カメラの印と同じ排他ロック) を持ち、3 秒 move が無ければ外す。取れなければ他の host が動かしているので、この host は何もしない
//! - 管理者権限で動いている窓 (UAC の確認・管理者で開いたアプリ) は Windows の決まり (UIPI) で押せない

use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::Instant;

use cam_pointer::{Board, Change, Pos};

use crate::lock;

#[cfg(windows)]
mod win;

/// 動かす側への命令
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Draw {
    /// 本物のカーソルをそこへ動かす
    Cursor { pos: Pos },
    /// 本物のカーソルをそこへ動かして左クリック
    Press { pos: Pos },
    /// そこに波紋を 1 回 (`slot` が色。`cam_pointer::COLORS`)
    Ripple { slot: usize, pos: Pos },
}

/// 起動時に 1 回 (Windows だけ): 座標を物理ピクセルで扱う (Per-Monitor v2)
pub fn init() {
    #[cfg(windows)]
    win::set_dpi_awareness();
}

/// 動かす側を起こす。Windows 以外は動かさない (None)
fn spawn_drawer() -> Option<Sender<Draw>> {
    #[cfg(windows)]
    return win::spawn();
    #[cfg(not(windows))]
    None
}

/// 印の持ち方
enum Hold {
    /// 持っていない (誰も動かしていない・他の host が持っている)
    No,
    Locked(#[allow(dead_code)] lock::Lock),
    /// 印のファイル自体が扱えない: 止めないよう印なしで動かす
    Unlocked,
}

pub struct Pointer {
    board: Board,
    lock_path: PathBuf,
    hold: Hold,
    /// 他の host が動かしていると伝えた (印が取れるまで繰り返さない)
    told_busy: bool,
    drawer: Option<Sender<Draw>>,
    /// 動かす側を起こした (Windows 以外・起こせなかったときも 1 回だけ)
    spawned: bool,
    spawn: Box<dyn FnMut() -> Option<Sender<Draw>>>,
}

impl Default for Pointer {
    fn default() -> Self {
        Self::with(lock::pointer_path(), Box::new(spawn_drawer))
    }
}

impl Pointer {
    fn with(lock_path: PathBuf, spawn: Box<dyn FnMut() -> Option<Sender<Draw>>>) -> Self {
        Self { board: Board::default(), lock_path, hold: Hold::No, told_busy: false, drawer: None, spawned: false, spawn }
    }

    /// 拡張から来た 1 通 (`viewer_id` は送り手。波紋の色を分ける)。読めないもの・知らない `t` は捨てる
    pub fn on_message(&mut self, viewer_id: &str, text: &str, now: Instant, log: &mut dyn FnMut(String)) {
        let Some(msg) = cam_pointer::parse(text) else {
            return;
        };
        let changes = self.board.apply(viewer_id, msg, now);
        self.handle(changes, log);
    }

    /// 巡ごと: 間引いて溜めた move を動かし、3 秒 move が無ければ印を外す
    pub fn poll(&mut self, now: Instant, log: &mut dyn FnMut(String)) {
        let changes = self.board.poll(now);
        self.handle(changes, log);
    }

    /// 動かしている途中 (main は巡を短くして、間引いた move と 3 秒の区切りを遅らせない)
    pub fn is_active(&self) -> bool {
        self.board.any_visible()
    }

    fn handle(&mut self, changes: Vec<Change>, log: &mut dyn FnMut(String)) {
        if changes.is_empty() {
            return;
        }
        for c in &changes {
            match c {
                Change::Show { viewer, pos, first: true, .. } => {
                    log(format!("{viewer}: カーソルを動かします (x={:.3} y={:.3})", pos.x, pos.y))
                }
                Change::Click { viewer, pos, .. } => log(format!("{viewer}: 左クリック (x={:.3} y={:.3})", pos.x, pos.y)),
                Change::Show { .. } | Change::Hide { .. } => {}
            }
        }
        // 印は動かしている間だけ持つ
        if self.board.any_visible() && matches!(self.hold, Hold::No) {
            self.hold = match lock::acquire(&self.lock_path, "ポインタ") {
                Ok(Some(l)) => Hold::Locked(l),
                Ok(None) => {
                    if !std::mem::replace(&mut self.told_busy, true) {
                        log("カーソルは同じ PC の他の host が動かしているので、この host は動かしません".into());
                    }
                    Hold::No
                }
                Err(e) => {
                    log(format!("{e}。印なしでカーソルを動かします"));
                    Hold::Unlocked
                }
            };
        }
        if !matches!(self.hold, Hold::No) {
            for c in changes {
                match c {
                    Change::Show { pos, .. } => self.draw(Draw::Cursor { pos }, log),
                    Change::Click { slot, pos, .. } => {
                        self.draw(Draw::Press { pos }, log);
                        self.draw(Draw::Ripple { slot, pos }, log);
                    }
                    Change::Hide { .. } => {}
                }
            }
        }
        if !self.board.any_visible() {
            self.hold = Hold::No;
            self.told_busy = false;
        }
    }

    fn draw(&mut self, d: Draw, log: &mut dyn FnMut(String)) {
        if !self.spawned {
            self.spawned = true;
            self.drawer = (self.spawn)();
            if self.drawer.is_none() {
                log("カーソルを動かすのは Windows だけです (この OS ではログだけ)".into());
            }
        }
        if let Some(tx) = &self.drawer {
            if tx.send(d).is_err() {
                self.drawer = None;
                log("カーソルを動かすスレッドが止まりました (以後は動かしません)".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    fn lock_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("alc-cam-host-pointer-{name}-{}.lock", std::process::id()))
    }

    fn pointer(name: &str) -> (Pointer, Receiver<Draw>) {
        let (tx, rx) = mpsc::channel();
        let mut tx = Some(tx);
        (Pointer::with(lock_path(name), Box::new(move || tx.take())), rx)
    }

    fn drawn(rx: &Receiver<Draw>) -> Vec<Draw> {
        rx.try_iter().collect()
    }

    #[test]
    fn moves_and_clicks_the_real_cursor() {
        let (mut p, rx) = pointer("draw");
        let mut logs = Vec::new();
        let t0 = Instant::now();
        p.on_message("screen-share", r#"{"t":"move","x":0.5,"y":0.25}"#, t0, &mut |m| logs.push(m));
        p.on_message("screen-share", r#"{"t":"click","x":0.75,"y":0.5}"#, t0 + Duration::from_millis(100), &mut |m| logs.push(m));
        p.on_message("screen-share", r#"{"t":"hide"}"#, t0 + Duration::from_millis(200), &mut |m| logs.push(m));
        let click = Pos { x: 0.75, y: 0.5 };
        // 押す前にその位置へ動かし、押して波紋。hide ではカーソルに何もしない
        assert_eq!(
            drawn(&rx),
            [
                Draw::Cursor { pos: Pos { x: 0.5, y: 0.25 } },
                Draw::Cursor { pos: click },
                Draw::Press { pos: click },
                Draw::Ripple { slot: 0, pos: click },
            ]
        );
        assert_eq!(logs, ["screen-share: カーソルを動かします (x=0.500 y=0.250)", "screen-share: 左クリック (x=0.750 y=0.500)"]);
        // 止まったら印を外す (次の host が取れる)
        assert!(!p.is_active());
        assert!(lock::acquire(&lock_path("draw"), "t").unwrap().is_some());
    }

    #[test]
    fn unknown_messages_are_dropped_silently() {
        let (mut p, rx) = pointer("unknown");
        let mut logs = Vec::new();
        for text in [r#"{"t":"wheel","x":0.5,"y":0.5}"#, "not json", r#"{"type":"ptz","action":"stop"}"#] {
            p.on_message("v1", text, Instant::now(), &mut |m| logs.push(m));
        }
        assert!(logs.is_empty() && drawn(&rx).is_empty());
    }

    #[test]
    fn moves_are_throttled_and_the_lock_is_released_after_idle() {
        let (mut p, rx) = pointer("idle");
        let mut logs = Vec::new();
        let t0 = Instant::now();
        p.on_message("a", r#"{"t":"move","x":0.1,"y":0.1}"#, t0, &mut |m| logs.push(m));
        p.on_message("a", r#"{"t":"move","x":0.2,"y":0.2}"#, t0 + Duration::from_millis(5), &mut |m| logs.push(m));
        assert!(p.is_active());
        p.poll(t0 + Duration::from_millis(40), &mut |m| logs.push(m));
        assert_eq!(drawn(&rx), [Draw::Cursor { pos: Pos { x: 0.1, y: 0.1 } }, Draw::Cursor { pos: Pos { x: 0.2, y: 0.2 } }]);
        assert!(lock::acquire(&lock_path("idle"), "t").unwrap().is_none(), "動かしている間は印を持つ");
        // 3 秒来なければ区切り: カーソルには何もせず、印を外す
        p.poll(t0 + Duration::from_millis(3005), &mut |m| logs.push(m));
        assert!(drawn(&rx).is_empty());
        assert!(!p.is_active());
        assert!(lock::acquire(&lock_path("idle"), "t").unwrap().is_some());
    }

    #[test]
    fn only_one_host_moves_the_cursor() {
        // 他の host が印を持っている間は動かさず、伝えるのは 1 回だけ
        let other = lock::acquire(&lock_path("busy"), "t").unwrap().unwrap();
        let (mut p, rx) = pointer("busy");
        let mut logs = Vec::new();
        let t0 = Instant::now();
        p.on_message("v1", r#"{"t":"move","x":0.1,"y":0.1}"#, t0, &mut |m| logs.push(m));
        p.on_message("v1", r#"{"t":"click","x":0.2,"y":0.2}"#, t0 + Duration::from_millis(100), &mut |m| logs.push(m));
        assert!(drawn(&rx).is_empty());
        assert_eq!(logs.iter().filter(|l| l.contains("他の host")).count(), 1, "{logs:?}");
        // 他の host が外したら、次の move から動かす
        drop(other);
        p.on_message("v1", r#"{"t":"move","x":0.3,"y":0.3}"#, t0 + Duration::from_millis(200), &mut |m| logs.push(m));
        assert_eq!(drawn(&rx), [Draw::Cursor { pos: Pos { x: 0.3, y: 0.3 } }]);
    }

    #[test]
    fn logs_once_when_nothing_can_move() {
        let mut p = Pointer::with(lock_path("nodraw"), Box::new(|| None));
        let mut logs = Vec::new();
        let t0 = Instant::now();
        p.on_message("v1", r#"{"t":"move","x":0.1,"y":0.1}"#, t0, &mut |m| logs.push(m));
        p.on_message("v1", r#"{"t":"move","x":0.2,"y":0.2}"#, t0 + Duration::from_millis(100), &mut |m| logs.push(m));
        assert_eq!(logs.iter().filter(|l| l.contains("Windows だけ")).count(), 1, "{logs:?}");
    }
}
