//! 画面共有のマウス: 管理者が拠点 PC の画面共有の映像の上で動かす・押すと、その PC の本物のカーソルが動き・押される。
//! I/O を持たない (カーソルを動かし押すのは host の `pointer.rs` が Windows だけで)。
//!
//! - 見る側 (alc-app の画面共有) は映像 (`<video>`、object-fit: contain) の上の mousemove / click を、黒帯を除いた映像に対する
//!   割合 (0..1) に直し ([`contain`] と同じ式)、画面共有 → alc の画面 → 拡張 (`cam_pointer`) → host の stdin で届ける。move は最大 30Hz
//! - host は 1 通ずつ [`parse`] し、[`Board`] が送り手ごとの状態 (波紋の色・最後の move・間引き) を持つ。
//!   3 秒 ([`IDLE`]) move が来なければ区切る。割合 → 画面座標は [`to_screen`] (変換先はプライマリモニター)
//!
//! メッセージ (JSON、見る側 → host。`t` 以外の欄は種類ごと):
//!
//! ```json
//! {"t":"move","x":0.5,"y":0.25}
//! {"t":"click","x":0.5,"y":0.25}
//! {"t":"hide"}
//! ```
//!
//! 知らない `t`・読めないものは捨てる (後方互換: 新しい見る側が足した種類を古い host が黙って無視できる)。

use std::time::{Duration, Instant};

/// move の最短の間 (30Hz)。見る側もこの間隔に間引いて送る。host も念のため同じ間隔に間引いて描く
pub const MAX_RATE: Duration = Duration::from_millis(33);
/// これだけ move (か click) が来なければ、その人のポインタを消す
pub const IDLE: Duration = Duration::from_secs(3);
/// 同時に出せるポインタの数 (= 見る人の上限)
pub const SLOTS: usize = 4;
/// 見る人ごとの色 (RGB)。来た順に空いている枠を割り当て、離れるまで変えない
pub const COLORS: [(u8, u8, u8); SLOTS] = [
    (0xE5, 0x39, 0x35), // 赤
    (0x1E, 0x88, 0xE5), // 青
    (0x43, 0xA0, 0x47), // 緑
    (0xFB, 0x8C, 0x00), // 橙
];

/// 共有している画面に対する割合。左上が (0, 0)、右下が (1, 1)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pos {
    pub x: f64,
    pub y: f64,
}

impl Pos {
    /// 有限でなければ None。範囲外は端に寄せる (見る側の丸めで 1.0000001 等が来る)
    pub fn new(x: f64, y: f64) -> Option<Pos> {
        (x.is_finite() && y.is_finite()).then(|| Pos { x: x.clamp(0.0, 1.0), y: y.clamp(0.0, 1.0) })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Msg {
    Move(Pos),
    Click(Pos),
    Hide,
}

/// データチャネル `pointer` の 1 通。知らない `t`・座標が数でない・JSON でないものは None (捨てる)
pub fn parse(text: &str) -> Option<Msg> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let pos = || Pos::new(v.get("x")?.as_f64()?, v.get("y")?.as_f64()?);
    match v.get("t")?.as_str()? {
        "move" => pos().map(Msg::Move),
        "click" => pos().map(Msg::Click),
        "hide" => Some(Msg::Hide),
        _ => None,
    }
}

/// object-fit: contain の要素の中の位置 → 映像に対する割合。黒帯 (映像の外) なら None。
/// `content` は映像の大きさ (videoWidth, videoHeight)、`frame` は要素の大きさ、`at` は要素の左上からの位置 (同じ単位)。
/// 見る側 (`test/viewer.html` の `pointerPos`、alc-app) は同じ式で計算する
pub fn contain(content: (f64, f64), frame: (f64, f64), at: (f64, f64)) -> Option<Pos> {
    let (cw, ch) = content;
    let (fw, fh) = frame;
    if [cw, ch, fw, fh].iter().any(|v| !v.is_finite() || *v <= 0.0) {
        return None;
    }
    let scale = (fw / cw).min(fh / ch);
    let (dw, dh) = (cw * scale, ch * scale);
    let x = (at.0 - (fw - dw) / 2.0) / dw;
    let y = (at.1 - (fh - dh) / 2.0) / dh;
    ((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)).then_some(Pos { x, y })
}

/// 画面の矩形 (Win32 の RECT と同じく right・bottom は含まない)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// 割合 → 画面座標 (物理ピクセル)。必ず矩形の中 (右端・下端は right - 1・bottom - 1) に入る
pub fn to_screen(pos: Pos, r: Rect) -> (i32, i32) {
    let axis = |lo: i32, hi: i32, f: f64| {
        let n = (hi - lo).max(1);
        lo + ((f * n as f64).floor() as i32).clamp(0, n - 1)
    };
    (axis(r.left, r.right, pos.x), axis(r.top, r.bottom, pos.y))
}

/// 画面座標 → `SendInput` の絶対座標 (`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`)。仮想画面 (全モニターを囲む矩形) の
/// 左上が 0、右下の画素が 65535 になる。仮想画面の外は端に寄せる
pub fn to_absolute((x, y): (i32, i32), virt: Rect) -> (i32, i32) {
    let axis = |v: i32, lo: i32, hi: i32| {
        let n = i64::from((hi - lo - 1).max(1));
        let d = i64::from(v.clamp(lo, hi - 1) - lo);
        ((d * 65535 + n / 2) / n) as i32
    };
    (axis(x, virt.left, virt.right), axis(y, virt.top, virt.bottom))
}

/// 最短の間 (`gap`) より詰めて来たものは最後の 1 つだけ溜め、間が空いたら [`Throttle::poll`] で出す (最後の値優先)
#[derive(Debug, Clone)]
pub struct Throttle<T> {
    gap: Duration,
    last: Option<Instant>,
    pending: Option<T>,
}

impl<T> Throttle<T> {
    pub fn new(gap: Duration) -> Self {
        Self { gap, last: None, pending: None }
    }

    /// 間が空いていればすぐ出す。詰まっていれば溜める (前に溜めたものは捨てる)
    pub fn offer(&mut self, now: Instant, v: T) -> Option<T> {
        if self.last.is_some_and(|t| now.duration_since(t) < self.gap) {
            self.pending = Some(v);
            return None;
        }
        self.last = Some(now);
        self.pending = None;
        Some(v)
    }

    /// 溜めたものが出せる時刻になっていれば出す
    pub fn poll(&mut self, now: Instant) -> Option<T> {
        if self.pending.is_some() && self.last.is_none_or(|t| now.duration_since(t) >= self.gap) {
            self.last = Some(now);
            return self.pending.take();
        }
        None
    }

    /// 溜めたものを捨てる (消した・クリックで位置が決まった)
    pub fn clear(&mut self) {
        self.pending = None;
    }
}

/// ポインタを消した理由
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hidden {
    /// 見る側が `hide` を送った
    Asked,
    /// [`IDLE`] の間 move が来なかった
    Idle,
    /// 見る人が離れた
    Left,
}

/// 描き方の変化。`slot` が色 ([`COLORS`]) と窓の番号
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// その位置に出す (動かす)。`first` は消えていた (か初めての) ところから出した
    Show {
        viewer: String,
        slot: usize,
        pos: Pos,
        first: bool,
    },
    /// その位置に波紋を 1 回
    Click {
        viewer: String,
        slot: usize,
        pos: Pos,
    },
    Hide {
        viewer: String,
        slot: usize,
        why: Hidden,
    },
}

#[derive(Debug)]
struct Mark {
    viewer: String,
    visible: bool,
    last_active: Instant,
    throttle: Throttle<Pos>,
}

/// 見る人ごとのポインタ。枠 (= 色) は来た順に空いているものを割り当て、離れる ([`Board::forget`]) まで持ち続ける
#[derive(Debug, Default)]
pub struct Board {
    slots: [Option<Mark>; SLOTS],
}

impl Board {
    /// その人の枠 (無ければ空いている枠を割り当てる)。満杯なら None
    fn mark(&mut self, viewer: &str, now: Instant) -> Option<(usize, &mut Mark)> {
        let i = match self.slots.iter().position(|m| m.as_ref().is_some_and(|m| m.viewer == viewer)) {
            Some(i) => i,
            None => {
                let i = self.slots.iter().position(Option::is_none)?;
                self.slots[i] = Some(Mark { viewer: viewer.into(), visible: false, last_active: now, throttle: Throttle::new(MAX_RATE) });
                i
            }
        };
        self.slots[i].as_mut().map(|m| (i, m))
    }

    /// 1 通を当てる。描き方の変化を返す (間引かれた move は空。後で [`Board::poll`] が出す)
    pub fn apply(&mut self, viewer: &str, msg: Msg, now: Instant) -> Vec<Change> {
        if msg == Msg::Hide {
            // 枠を持っていない人の hide は何もしない (枠を割り当てない)
            let Some(i) = self.slot_of(viewer) else {
                return Vec::new();
            };
            let Some(m) = self.slots[i].as_mut() else {
                return Vec::new();
            };
            m.throttle.clear();
            if !std::mem::replace(&mut m.visible, false) {
                return Vec::new();
            }
            return vec![Change::Hide { viewer: viewer.into(), slot: i, why: Hidden::Asked }];
        }
        let Some((slot, m)) = self.mark(viewer, now) else {
            return Vec::new();
        };
        m.last_active = now;
        let viewer = viewer.to_string();
        match msg {
            Msg::Move(p) => match m.throttle.offer(now, p) {
                Some(pos) => vec![Change::Show { viewer, slot, pos, first: !std::mem::replace(&mut m.visible, true) }],
                None => Vec::new(),
            },
            // クリックは間引かない。その位置へ動かしてから波紋 (溜めていた move は古いので捨てる)
            Msg::Click(pos) => {
                m.throttle.clear();
                let first = !std::mem::replace(&mut m.visible, true);
                vec![Change::Show { viewer: viewer.clone(), slot, pos, first }, Change::Click { viewer, slot, pos }]
            }
            Msg::Hide => unreachable!(),
        }
    }

    /// 時間で起きる変化: 間引いて溜めた move を出す・[`IDLE`] の間 move が無い人を消す。巡ごとに呼ぶ
    pub fn poll(&mut self, now: Instant) -> Vec<Change> {
        let mut out = Vec::new();
        for (slot, m) in self.slots.iter_mut().enumerate() {
            let Some(m) = m.as_mut().filter(|m| m.visible) else {
                continue;
            };
            if let Some(pos) = m.throttle.poll(now) {
                out.push(Change::Show { viewer: m.viewer.clone(), slot, pos, first: false });
            }
            if now.duration_since(m.last_active) >= IDLE {
                m.visible = false;
                m.throttle.clear();
                out.push(Change::Hide { viewer: m.viewer.clone(), slot, why: Hidden::Idle });
            }
        }
        out
    }

    /// 見る人が離れた: 枠を空ける (出ていれば消す)
    pub fn forget(&mut self, viewer: &str) -> Vec<Change> {
        let Some(slot) = self.slot_of(viewer) else {
            return Vec::new();
        };
        match self.slots[slot].take() {
            Some(m) if m.visible => vec![Change::Hide { viewer: m.viewer, slot, why: Hidden::Left }],
            _ => Vec::new(),
        }
    }

    /// 枠を持っている見る人 (離れた人の取りこぼしを呼び手が [`Board::forget`] するため)
    pub fn viewers(&self) -> Vec<String> {
        self.slots.iter().flatten().map(|m| m.viewer.clone()).collect()
    }

    pub fn slot_of(&self, viewer: &str) -> Option<usize> {
        self.slots.iter().position(|m| m.as_ref().is_some_and(|m| m.viewer == viewer))
    }

    /// どれか 1 つでも出ている
    pub fn any_visible(&self) -> bool {
        self.slots.iter().flatten().any(|m| m.visible)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos(x: f64, y: f64) -> Pos {
        Pos { x, y }
    }

    #[test]
    fn parses_known_messages() {
        assert_eq!(parse(r#"{"t":"move","x":0.5,"y":0.25}"#), Some(Msg::Move(pos(0.5, 0.25))));
        assert_eq!(parse(r#"{"t":"click","x":0,"y":1}"#), Some(Msg::Click(pos(0.0, 1.0))));
        assert_eq!(parse(r#"{"t":"hide"}"#), Some(Msg::Hide));
        // 余分な欄は見ない
        assert_eq!(parse(r#"{"t":"hide","x":3}"#), Some(Msg::Hide));
        assert_eq!(parse(r#"{"t":"move","x":0.1,"y":0.2,"v":2}"#), Some(Msg::Move(pos(0.1, 0.2))));
    }

    #[test]
    fn clamps_out_of_range_coordinates() {
        assert_eq!(parse(r#"{"t":"move","x":1.0000001,"y":-0.2}"#), Some(Msg::Move(pos(1.0, 0.0))));
        assert_eq!(parse(r#"{"t":"click","x":7,"y":0.5}"#), Some(Msg::Click(pos(1.0, 0.5))));
    }

    #[test]
    fn drops_unknown_or_broken_messages() {
        for text in [
            r#"{"t":"scroll","x":0.5,"y":0.5}"#,  // 知らない t (新しい見る側が足した種類)
            r#"{"type":"move","x":0.5,"y":0.5}"#, // t が無い
            r#"{"t":1}"#,
            r#"{"t":"move","x":"0.5","y":0.5}"#, // 数でない
            r#"{"t":"move","x":0.5}"#,           // y が無い
            r#"{"t":"click"}"#,
            r#"{"type":"ptz","action":"move","dir":"up"}"#, // 隣のチャネルのもの
            "move",
            "",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
        // JSON は NaN・Infinity を書けないので、有限でない値は Pos::new で落とす
        assert_eq!(Pos::new(f64::NAN, 0.5), None);
        assert_eq!(Pos::new(0.5, f64::INFINITY), None);
    }

    #[test]
    fn contain_without_bars() {
        // 映像と要素の比が同じ: 黒帯なし
        assert_eq!(contain((1920.0, 1080.0), (640.0, 360.0), (320.0, 90.0)), Some(pos(0.5, 0.25)));
        assert_eq!(contain((1920.0, 1080.0), (640.0, 360.0), (0.0, 0.0)), Some(pos(0.0, 0.0)));
        assert_eq!(contain((1920.0, 1080.0), (640.0, 360.0), (640.0, 360.0)), Some(pos(1.0, 1.0)));
    }

    #[test]
    fn contain_skips_letterbox_bars_top_and_bottom() {
        // 16:9 の映像を 640x480 の要素に: 高さ 360、上下に 60 ずつの黒帯
        let c = |x, y| contain((1920.0, 1080.0), (640.0, 480.0), (x, y));
        assert_eq!(c(320.0, 60.0), Some(pos(0.5, 0.0)));
        assert_eq!(c(320.0, 240.0), Some(pos(0.5, 0.5)));
        assert_eq!(c(160.0, 420.0), Some(pos(0.25, 1.0)));
        assert_eq!(c(320.0, 59.0), None, "上の黒帯");
        assert_eq!(c(320.0, 421.0), None, "下の黒帯");
    }

    #[test]
    fn contain_skips_pillarbox_bars_left_and_right() {
        // 4:3 の映像を 1000x300 の要素に: 幅 400、左右に 300 ずつの黒帯
        let c = |x, y| contain((1024.0, 768.0), (1000.0, 300.0), (x, y));
        assert_eq!(c(300.0, 0.0), Some(pos(0.0, 0.0)));
        assert_eq!(c(500.0, 150.0), Some(pos(0.5, 0.5)));
        assert_eq!(c(700.0, 300.0), Some(pos(1.0, 1.0)));
        assert_eq!(c(299.0, 150.0), None, "左の黒帯");
        assert_eq!(c(701.0, 150.0), None, "右の黒帯");
        // 要素の外
        assert_eq!(c(500.0, -1.0), None);
    }

    #[test]
    fn contain_needs_sizes() {
        // 映像がまだ来ていない (videoWidth 0) ・要素が隠れている
        assert_eq!(contain((0.0, 0.0), (640.0, 360.0), (10.0, 10.0)), None);
        assert_eq!(contain((1920.0, 1080.0), (0.0, 360.0), (10.0, 10.0)), None);
        assert_eq!(contain((1920.0, f64::NAN), (640.0, 360.0), (10.0, 10.0)), None);
    }

    #[test]
    fn to_screen_maps_into_the_monitor() {
        let r = Rect { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert_eq!(to_screen(pos(0.0, 0.0), r), (0, 0));
        assert_eq!(to_screen(pos(0.5, 0.5), r), (960, 540));
        // 右下の端は矩形の中 (right・bottom は含まない)
        assert_eq!(to_screen(pos(1.0, 1.0), r), (1919, 1079));
        // プライマリでも左上が 0 でない (DPI の違う並べ方)・負の座標の矩形
        let r = Rect { left: -2560, top: -200, right: 0, bottom: 1240 };
        assert_eq!(to_screen(pos(0.0, 0.0), r), (-2560, -200));
        assert_eq!(to_screen(pos(0.25, 0.5), r), (-1920, 520));
        assert_eq!(to_screen(pos(1.0, 1.0), r), (-1, 1239));
        // 大きさ 0 の矩形でも左上に留まる
        let r = Rect { left: 10, top: 20, right: 10, bottom: 20 };
        assert_eq!(to_screen(pos(0.7, 0.7), r), (10, 20));
    }

    #[test]
    fn throttle_passes_first_and_keeps_only_the_latest() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut t = Throttle::new(MAX_RATE);
        assert_eq!(t.offer(ms(0), 1), Some(1));
        // 33ms より詰めて来たものは最後の 1 つだけ溜める
        assert_eq!(t.offer(ms(10), 2), None);
        assert_eq!(t.offer(ms(20), 3), None);
        assert_eq!(t.poll(ms(30)), None, "まだ出せない");
        assert_eq!(t.poll(ms(33)), Some(3));
        assert_eq!(t.poll(ms(100)), None, "出したら空");
        // 間が空いていればすぐ出す
        assert_eq!(t.offer(ms(100), 4), Some(4));
        assert_eq!(t.offer(ms(110), 5), None);
        t.clear();
        assert_eq!(t.poll(ms(200)), None);
        // 1 秒に 100 通来ても、出るのは 30 通前後
        let mut t = Throttle::new(MAX_RATE);
        let mut sent = 0;
        for i in 0..100 {
            let now = ms(i * 10);
            sent += t.offer(now, i).is_some() as u32 + t.poll(now).is_some() as u32;
        }
        assert!((25..=31).contains(&sent), "{sent}");
    }

    fn shows(c: &[Change]) -> Vec<(usize, Pos, bool)> {
        c.iter().filter_map(|c| if let Change::Show { slot, pos, first, .. } = c { Some((*slot, *pos, *first)) } else { None }).collect()
    }

    #[test]
    fn board_assigns_fixed_colors_per_viewer() {
        let now = Instant::now();
        let mut b = Board::default();
        b.apply("a", Msg::Move(pos(0.1, 0.1)), now);
        b.apply("b", Msg::Move(pos(0.2, 0.2)), now);
        assert_eq!((b.slot_of("a"), b.slot_of("b")), (Some(0), Some(1)));
        // 消えても (hide) 枠は持ち続ける = 同じ色で出直す
        b.apply("a", Msg::Hide, now);
        let c = b.apply("a", Msg::Move(pos(0.3, 0.3)), now + Duration::from_secs(1));
        assert_eq!(shows(&c), [(0, pos(0.3, 0.3), true)]);
        // 離れたら空き、次に来た人がその枠を使う
        b.forget("a");
        b.apply("c", Msg::Move(pos(0.4, 0.4)), now);
        assert_eq!(b.slot_of("c"), Some(0));
        // 4 人まで。5 人目は出さない
        b.apply("d", Msg::Move(pos(0.5, 0.5)), now);
        b.apply("e", Msg::Move(pos(0.5, 0.5)), now);
        assert_eq!(b.slot_of("e"), Some(3));
        assert!(b.apply("f", Msg::Move(pos(0.5, 0.5)), now).is_empty());
        assert_eq!(b.viewers(), ["c", "b", "d", "e"]);
        assert_eq!(b.slot_of("f"), None);
        assert_eq!(COLORS.len(), SLOTS);
    }

    #[test]
    fn board_throttles_moves_and_flushes_the_last_one() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut b = Board::default();
        assert_eq!(shows(&b.apply("a", Msg::Move(pos(0.1, 0.1)), ms(0))), [(0, pos(0.1, 0.1), true)]);
        assert!(b.apply("a", Msg::Move(pos(0.2, 0.2)), ms(10)).is_empty());
        assert!(b.apply("a", Msg::Move(pos(0.3, 0.3)), ms(20)).is_empty());
        assert!(b.poll(ms(25)).is_empty());
        assert_eq!(shows(&b.poll(ms(40))), [(0, pos(0.3, 0.3), false)]);
        // 他の人の move は別に間引く
        assert_eq!(shows(&b.apply("b", Msg::Move(pos(0.9, 0.9)), ms(41))), [(1, pos(0.9, 0.9), true)]);
    }

    #[test]
    fn board_hides_after_idle() {
        let t0 = Instant::now();
        let mut b = Board::default();
        b.apply("a", Msg::Move(pos(0.1, 0.1)), t0);
        b.apply("b", Msg::Move(pos(0.1, 0.1)), t0 + Duration::from_secs(2));
        assert!(b.poll(t0 + Duration::from_millis(2999)).is_empty());
        let c = b.poll(t0 + IDLE);
        assert_eq!(c, [Change::Hide { viewer: "a".into(), slot: 0, why: Hidden::Idle }]);
        assert!(b.any_visible(), "b はまだ出ている");
        // 消えた人は何度 poll しても消し直さない
        assert_eq!(b.poll(t0 + Duration::from_secs(5)), [Change::Hide { viewer: "b".into(), slot: 1, why: Hidden::Idle }]);
        assert!(b.poll(t0 + Duration::from_secs(9)).is_empty());
        assert!(!b.any_visible());
    }

    #[test]
    fn board_click_moves_then_ripples_without_throttle() {
        let t0 = Instant::now();
        let mut b = Board::default();
        b.apply("a", Msg::Move(pos(0.1, 0.1)), t0);
        b.apply("a", Msg::Move(pos(0.2, 0.2)), t0 + Duration::from_millis(5)); // 溜まる
        let c = b.apply("a", Msg::Click(pos(0.7, 0.7)), t0 + Duration::from_millis(10));
        assert_eq!(
            c,
            [
                Change::Show { viewer: "a".into(), slot: 0, pos: pos(0.7, 0.7), first: false },
                Change::Click { viewer: "a".into(), slot: 0, pos: pos(0.7, 0.7) }
            ]
        );
        // 溜めていた古い move は出さない
        assert!(b.poll(t0 + Duration::from_millis(100)).is_empty());
        // 消えているところへの click は出してから波紋
        let mut b = Board::default();
        assert_eq!(shows(&b.apply("a", Msg::Click(pos(0.5, 0.5)), t0)), [(0, pos(0.5, 0.5), true)]);
    }

    #[test]
    fn board_hide_and_forget() {
        let t0 = Instant::now();
        let mut b = Board::default();
        // 出ていない人の hide・forget は何もしない (枠も取らない)
        assert!(b.apply("a", Msg::Hide, t0).is_empty());
        assert_eq!(b.slot_of("a"), None);
        assert!(b.forget("a").is_empty());
        b.apply("a", Msg::Move(pos(0.1, 0.1)), t0);
        b.apply("a", Msg::Move(pos(0.2, 0.2)), t0 + Duration::from_millis(5)); // 溜まる
        assert_eq!(b.apply("a", Msg::Hide, t0), [Change::Hide { viewer: "a".into(), slot: 0, why: Hidden::Asked }]);
        assert!(b.apply("a", Msg::Hide, t0).is_empty(), "2 回目は何もしない");
        assert!(b.poll(t0 + Duration::from_millis(100)).is_empty(), "溜めた move は捨てた");
        b.apply("a", Msg::Move(pos(0.1, 0.1)), t0 + Duration::from_secs(1));
        assert_eq!(b.forget("a"), [Change::Hide { viewer: "a".into(), slot: 0, why: Hidden::Left }]);
        assert!(!b.any_visible());
        assert_eq!(b.slot_of("a"), None);
    }

    #[test]
    fn absolute_spans_the_virtual_desktop() {
        // 1920x1080 が 1 枚: 左上 0・右下の画素 65535・中央はおよそ半分
        let one = Rect { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert_eq!(to_absolute((0, 0), one), (0, 0));
        assert_eq!(to_absolute((1919, 1079), one), (65535, 65535));
        assert_eq!(to_absolute((960, 540), one), (32785, 32798));
        // 左にもう 1 枚 (仮想画面の左端が負): プライマリの左上は 0 ではない
        let two = Rect { left: -1920, top: 0, right: 1920, bottom: 1080 };
        assert_eq!(to_absolute((0, 0), two), (32776, 0));
        // 外は端に寄せる
        assert_eq!(to_absolute((5000, -10), one), (65535, 0));
    }
}
