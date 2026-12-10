//! 見る側 → 拠点 PC の画面へのリモートポインタ。見る人ごとのデータチャネル `pointer` の 1 通を
//! `cam_pointer::Board` に当て、出す・動かす・波紋・消すを描く側へ送る。
//!
//! - 描くのは Windows だけ (`win.rs`: 専用のスレッドで Win32 のメッセージループを回し、最前面・透明・クリック透過の
//!   小さい窓を見る人ごとに出す)。他の OS は描かない (ログだけ出す。e2e はこれを見る)
//! - 1 台の PC でカメラごとに host が動くので、画面に出すのは 1 つの host だけ。出している間だけ印
//!   (`lock::pointer_path`、カメラの印と同じ排他ロック) を持ち、全員のポインタが消えたら外す。取れなければ
//!   他の host が出しているので、この host は描かない (ログに 1 回だけ残す)
//! - ポインタは画面のキャプチャに映ってよい (画面共有の見る側が自分のポインタの位置を確かめられる)
//! - 届き方は 2 つ: カメラの見る人のデータチャネル `pointer` (id = cam-room の viewer_id) と、拡張からの `pointer`
//!   (0.5.2〜。拠点 PC の画面共有の見る側から拡張経由。id は [`ext_id`] で前に `ext:` を付けて分ける。
//!   カメラの見る人ではないので [`Pointer::retain`] では消さず、3 秒 move が無ければ消える)

use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::Instant;

use cam_pointer::{Board, Change, Hidden, Pos};

use crate::lock;

#[cfg(windows)]
mod win;

const EXT_PREFIX: &str = "ext:";

/// 拡張から来たポインタの id (カメラの見る人の viewer_id とぶつからないように分ける)
pub fn ext_id(viewer_id: &str) -> String {
    format!("{EXT_PREFIX}{viewer_id}")
}

/// 描く側への命令。`slot` が色と窓の番号 (`cam_pointer::COLORS`)
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Draw {
    Show { slot: usize, pos: Pos },
    Click { slot: usize, pos: Pos },
    Hide { slot: usize },
}

/// 起動時に 1 回 (Windows だけ): 窓の座標を物理ピクセルで扱う (Per-Monitor v2)
pub fn init() {
    #[cfg(windows)]
    win::set_dpi_awareness();
}

/// 描く側を起こす。Windows 以外は描かない (None)
fn spawn_drawer() -> Option<Sender<Draw>> {
    #[cfg(windows)]
    return win::spawn();
    #[cfg(not(windows))]
    None
}

/// 印の持ち方
enum Hold {
    /// 持っていない (誰のポインタも出ていない・他の host が持っている)
    No,
    Locked(#[allow(dead_code)] lock::Lock),
    /// 印のファイル自体が扱えない: 描くのを止めないよう印なしで出す
    Unlocked,
}

pub struct Pointer {
    board: Board,
    lock_path: PathBuf,
    hold: Hold,
    /// 他の host が出していると伝えた (印が取れるまで繰り返さない)
    told_busy: bool,
    drawer: Option<Sender<Draw>>,
    /// 描く側を起こした (Windows 以外・起こせなかったときも 1 回だけ)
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

    /// 見る側からの 1 通。読めないもの・知らない `t` は捨てる
    pub fn on_message(&mut self, viewer_id: &str, text: &str, now: Instant, log: &mut dyn FnMut(String)) {
        let Some(msg) = cam_pointer::parse(text) else {
            return;
        };
        let changes = self.board.apply(viewer_id, msg, now);
        self.handle(changes, log);
    }

    /// 巡ごと: 間引いて溜めた move を描き、3 秒 move が無い人を消す
    pub fn poll(&mut self, now: Instant, log: &mut dyn FnMut(String)) {
        let changes = self.board.poll(now);
        self.handle(changes, log);
    }

    /// 見る人が離れた
    pub fn forget(&mut self, viewer_id: &str, log: &mut dyn FnMut(String)) {
        let changes = self.board.forget(viewer_id);
        self.handle(changes, log);
    }

    /// どれか出ている (main は出ている間、巡を短くして間引いた move と 3 秒の非表示を遅らせない)
    pub fn is_active(&self) -> bool {
        self.board.any_visible()
    }

    /// `ids` (今居る見る人) に居ない人のポインタを消して枠を空ける。拡張から来たもの (`ext:`) は対象外。見る人を外す道 (stop・切断・映像の失敗) は
    /// いくつもあるので、main は巡ごとにこれで揃える
    pub fn retain(&mut self, ids: &[String], log: &mut dyn FnMut(String)) {
        for viewer in self.board.viewers() {
            if !viewer.starts_with(EXT_PREFIX) && !ids.contains(&viewer) {
                self.forget(&viewer, log);
            }
        }
    }

    fn handle(&mut self, changes: Vec<Change>, log: &mut dyn FnMut(String)) {
        if changes.is_empty() {
            return;
        }
        for c in &changes {
            match c {
                Change::Show { viewer, slot, pos, first: true } => {
                    log(format!("見る人 {viewer}: ポインタを表示 (色 {}・x={:.3} y={:.3})", slot + 1, pos.x, pos.y))
                }
                Change::Click { viewer, pos, .. } => log(format!("見る人 {viewer}: ポインタでクリック (x={:.3} y={:.3})", pos.x, pos.y)),
                Change::Hide { viewer, why, .. } => {
                    let why = match why {
                        Hidden::Asked => "見る側の hide",
                        Hidden::Idle => "3 秒 move なし",
                        Hidden::Left => "見る人が離れた",
                    };
                    log(format!("見る人 {viewer}: ポインタを消しました ({why})"))
                }
                Change::Show { .. } => {}
            }
        }
        // 印は出している間だけ持つ
        if self.board.any_visible() && matches!(self.hold, Hold::No) {
            self.hold = match lock::acquire(&self.lock_path, "ポインタ") {
                Ok(Some(l)) => Hold::Locked(l),
                Ok(None) => {
                    if !std::mem::replace(&mut self.told_busy, true) {
                        log("ポインタは同じ PC の他の host が出しているので、この host は出しません".into());
                    }
                    Hold::No
                }
                Err(e) => {
                    log(format!("{e}。印なしでポインタを出します"));
                    Hold::Unlocked
                }
            };
        }
        if !matches!(self.hold, Hold::No) {
            for c in changes {
                self.draw(
                    match c {
                        Change::Show { slot, pos, .. } => Draw::Show { slot, pos },
                        Change::Click { slot, pos, .. } => Draw::Click { slot, pos },
                        Change::Hide { slot, .. } => Draw::Hide { slot },
                    },
                    log,
                );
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
                log("ポインタを画面に描くのは Windows だけです (この OS ではログだけ)".into());
            }
        }
        if let Some(tx) = &self.drawer {
            if tx.send(d).is_err() {
                self.drawer = None;
                log("ポインタの窓のスレッドが止まりました (以後は描きません)".into());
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
    fn draws_and_logs_show_click_hide() {
        let (mut p, rx) = pointer("draw");
        let mut logs = Vec::new();
        let t0 = Instant::now();
        p.on_message("v1", r#"{"t":"move","x":0.5,"y":0.25}"#, t0, &mut |m| logs.push(m));
        p.on_message("v1", r#"{"t":"click","x":0.75,"y":0.5}"#, t0 + Duration::from_millis(100), &mut |m| logs.push(m));
        p.on_message("v1", r#"{"t":"hide"}"#, t0 + Duration::from_millis(200), &mut |m| logs.push(m));
        let half = Pos { x: 0.5, y: 0.25 };
        let click = Pos { x: 0.75, y: 0.5 };
        assert_eq!(
            drawn(&rx),
            [
                Draw::Show { slot: 0, pos: half },
                Draw::Show { slot: 0, pos: click },
                Draw::Click { slot: 0, pos: click },
                Draw::Hide { slot: 0 }
            ]
        );
        assert_eq!(
            logs,
            [
                "見る人 v1: ポインタを表示 (色 1・x=0.500 y=0.250)",
                "見る人 v1: ポインタでクリック (x=0.750 y=0.500)",
                "見る人 v1: ポインタを消しました (見る側の hide)",
            ]
        );
        // 消えたら印を外す (次の host が取れる)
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
    fn idle_and_leaving_hide_the_pointer() {
        let (mut p, rx) = pointer("idle");
        let mut logs = Vec::new();
        let t0 = Instant::now();
        p.on_message("v1", r#"{"t":"move","x":0.1,"y":0.1}"#, t0, &mut |m| logs.push(m));
        p.on_message("v2", r#"{"t":"move","x":0.9,"y":0.9}"#, t0 + Duration::from_secs(2), &mut |m| logs.push(m));
        p.poll(t0 + Duration::from_secs(3), &mut |m| logs.push(m));
        // 拡張から来たもの (ext:) は見る人の一覧に居なくても消さない
        p.on_message(&ext_id("admin"), r#"{"t":"move","x":0.5,"y":0.5}"#, t0 + Duration::from_secs(2), &mut |m| logs.push(m));
        p.retain(&["v1".to_string()], &mut |m| logs.push(m));
        assert!(p.is_active());
        assert_eq!(p.board.slot_of("ext:admin"), Some(2));
        let d = drawn(&rx);
        assert_eq!(d[2], Draw::Hide { slot: 0 });
        assert_eq!(d[4], Draw::Hide { slot: 1 });
        assert_eq!(logs[2], "見る人 v1: ポインタを消しました (3 秒 move なし)");
        assert_eq!(logs[3], "見る人 ext:admin: ポインタを表示 (色 3・x=0.500 y=0.500)");
        assert_eq!(logs[4], "見る人 v2: ポインタを消しました (見る人が離れた)");
    }

    #[test]
    fn only_one_host_draws() {
        // 他の host が印を持っている間は描かず、伝えるのは 1 回だけ
        let other = lock::acquire(&lock_path("busy"), "t").unwrap().unwrap();
        let (mut p, rx) = pointer("busy");
        let mut logs = Vec::new();
        let t0 = Instant::now();
        p.on_message("v1", r#"{"t":"move","x":0.1,"y":0.1}"#, t0, &mut |m| logs.push(m));
        p.on_message("v1", r#"{"t":"move","x":0.2,"y":0.2}"#, t0 + Duration::from_millis(100), &mut |m| logs.push(m));
        assert!(drawn(&rx).is_empty());
        assert_eq!(logs.iter().filter(|l| l.contains("他の host")).count(), 1, "{logs:?}");
        // 他の host が外したら、次の move から描く
        drop(other);
        p.on_message("v1", r#"{"t":"move","x":0.3,"y":0.3}"#, t0 + Duration::from_millis(200), &mut |m| logs.push(m));
        assert_eq!(drawn(&rx), [Draw::Show { slot: 0, pos: Pos { x: 0.3, y: 0.3 } }]);
        // 描いている間は印を持っている
        assert!(lock::acquire(&lock_path("busy"), "t").unwrap().is_none());
    }

    #[test]
    fn logs_once_when_nothing_can_draw() {
        let mut p = Pointer::with(lock_path("nodraw"), Box::new(|| None));
        let mut logs = Vec::new();
        let t0 = Instant::now();
        p.on_message("v1", r#"{"t":"move","x":0.1,"y":0.1}"#, t0, &mut |m| logs.push(m));
        p.on_message("v1", r#"{"t":"move","x":0.2,"y":0.2}"#, t0 + Duration::from_millis(100), &mut |m| logs.push(m));
        assert_eq!(logs.iter().filter(|l| l.contains("Windows だけ")).count(), 1, "{logs:?}");
    }
}
