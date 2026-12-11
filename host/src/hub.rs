//! 1 台のカメラを複数の見る人へ配る束ね役。RTSP は 1 本で、届いたフレームを viewer ごとに複製する。
//!
//! - viewer は cam-room の DO が付けた `viewer_id` で引く (上限 [`MAX_VIEWERS`])
//! - 直近の GOP (キーフレームから) を 1 つ持ち、後から繋がった viewer にはそれを先に流す。
//!   キーフレームの AU は先頭に SPS/PPS を必ず含む (`cam_rtsp` の h264) ので、途中参加でもデコーダが組める
//! - viewer ごとに「キーフレームを渡したか」を持ち、渡す前の差分フレームは捨てる (次の IDR から流す)
//! - 1 人の送信の失敗はその人だけ外す。他の人とカメラには響かない
//! - 音声 (PCMU 20ms) は映像を流し始めた人へそのまま配る。送れなくても外さない (映像は続ける)
//!
//! - 見る人が 0 人の間も RTSP は張りっぱなしで、GOP は更新し続ける。最初の 1 人もつながった後に
//!   GOP (先頭は IDR) を受け取るので、カメラの次の IDR を待たない。RTSP が切れたら [`Hub::camera_lost`] で捨てる
//! - GOP を流し始めるのは、繋がって (ICE/DTLS) データチャネル `ptz` が開いてから (0.4.10〜)。開かない見る側 (古い見る側) のために
//!   繋がってから [`CHANNEL_WAIT`] たったら開いていなくても流す。繋がった直後に GOP (最大 [`MAX_GOP`] フレーム) を一気に流すと、
//!   同じ UDP で始まる SCTP の INIT 系と重なって落ち、チャネルが開くまで SCTP の再送 (初期 RTO 3 秒の倍々) を待つため
//!   (Refs ippoan/alc-app#838)。流すときも一気にでなく、見る人ごとに [`PACE_BYTES_PER_SEC`] を超えないよう巡ごとに分ける
//!   (流している間に来たフレームは後ろに並べる。並べている間にキーフレームが来たら古い分は捨ててそこから)
//!
//! - 見る人ごとに映像の元を録画の再生 (IDIS の NVR、0.5.11〜) に切り替えられる ([`Hub::set_rec`])。切り替えた人にはカメラの
//!   フレームと音を渡さず、[`Hub::on_rec_frame`] のフレームだけを渡す。戻すと GOP から流し直す。どちらの切り替えでも、
//!   見る人へ書く時刻はその人の前の続きに付け替え ([`Clock`])、次のキーフレームから流す
//!
//! I/O を持たない (WebRTC は [`Sink`] の向こう)。

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 1 部屋の見る人の上限 (cam-room の DO と同じ)。上り帯域 = 人数 × stream2 のため
pub const MAX_VIEWERS: usize = 4;
/// 溜めておく直近の GOP の上限 (フレーム数)。超えたら捨てて次のキーフレームを待つ
const MAX_GOP: usize = 300;
/// RTSP を張り直した後の最初のフレームを、前の最後のフレームのこれだけ後に置く (90kHz で 1/30 秒)
const REBASE_STEP: u64 = 3000;
/// 繋がってからデータチャネルが開くのを待つ上限。過ぎたら開いていなくても GOP を流す (チャネルを開かない古い見る側)
pub const CHANNEL_WAIT: Duration = Duration::from_secs(2);
/// GOP を流す速さの上限 (見る人ごと。1 MB/s = 8 Mbps)。stream2 (1 Mbps 前後) の 8 倍ほどで、2 秒の GOP なら 0.2 秒ほどで
/// 追いつく。上り回線とルーターの列を一気に埋めない (SCTP・STUN の小さいパケットを落とさない) ための上限
const PACE_BYTES_PER_SEC: u64 = 1_000_000;
/// 一度に流してよい量 (バケツの深さ)。stream2 の IDR 1 枚がまるごと入る大きさにして、最初の絵は待たせない
const PACE_BURST: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub key: bool,
    /// 90kHz
    pub ts: u64,
    pub data: Arc<[u8]>,
}

/// 見る人 1 人ぶんの送り先 (本物は `peer::Viewer`)
pub trait Sink {
    /// ICE/DTLS が繋がって映像を書ける
    fn is_connected(&self) -> bool;
    /// データチャネル `ptz` が開いた (SCTP の立ち上げが済んだ)
    fn channel_open(&self) -> bool;
    fn write(&mut self, f: &Frame) -> Result<(), String>;
    /// カメラの音 (PCMU 20ms ぶん)
    fn write_audio(&mut self, pcmu: &[u8]) -> Result<(), String>;
}

struct Slot<V> {
    v: V,
    /// キーフレームを渡した (= 以後の差分フレームを渡してよい)
    started: bool,
    phase: Phase,
    /// 録画を再生している (カメラのフレームと音を渡さない)
    rec: bool,
    /// この人へ書く時刻 (映像の元を切り替えたら前の続きに付け替える)
    clock: Timeline,
}

enum Phase {
    /// 繋がるのを待っている (`Some` は繋がったのを見た時刻。チャネルが開くのを待っている)
    Waiting(Option<Instant>),
    /// GOP とその後のフレームを少しずつ流している
    Draining(Pacer),
    /// 追いついた。カメラのフレームをそのまま渡す
    Live,
}

/// GOP を流す見る人 1 人ぶんの列とバケツ
struct Pacer {
    queue: VecDeque<Frame>,
    /// 今流してよいバイト数 (`PACE_BURST` まで溜まる)
    credit: u64,
    at: Instant,
}

impl Pacer {
    fn new(queue: VecDeque<Frame>, now: Instant) -> Self {
        Self { queue, credit: PACE_BURST, at: now }
    }

    /// 経った時間ぶん流してよい量を足す
    fn refill(&mut self, now: Instant) {
        let gained = now.saturating_duration_since(self.at).as_micros() as u64 * PACE_BYTES_PER_SEC / 1_000_000;
        if gained > 0 {
            self.credit = (self.credit + gained).min(PACE_BURST);
            self.at = now;
        }
    }

    /// 並べる。列が溢れるかキーフレームが来たら古い分は捨てる (流していない古いフレームを溜め続けない)
    fn push(&mut self, f: &Frame) {
        if f.key || self.queue.len() >= MAX_GOP {
            self.queue.clear();
        }
        self.queue.push_back(f.clone());
    }
}

/// [`Hub::flush_connected`] の結果
pub struct Flushed<V> {
    /// 送れなかった人 (外した)
    pub failed: Vec<(String, V, String)>,
    /// この巡で GOP を流し始めた人
    pub started: Vec<GopStart>,
}

/// GOP を流し始めた 1 人ぶん (診断のログ用)
#[derive(Debug, PartialEq)]
pub struct GopStart {
    pub viewer_id: String,
    pub frames: usize,
    pub bytes: usize,
    /// データチャネルが開いたので流し始めた (false は [`CHANNEL_WAIT`] を待ち切った)
    pub channel_open: bool,
    /// 繋がってから流し始めるまで
    pub waited: Duration,
}

pub struct Hub<V> {
    viewers: BTreeMap<String, Slot<V>>,
    gop: Vec<Frame>,
    timeline: Timeline,
}

/// カメラの時刻 → 見る人へ書く時刻。RTSP を張り直すとカメラの時刻は 0 から数え直すが、見る人の PeerConnection は
/// 続いているので、張り直した後の時刻を前の続きに付け替える (戻ると受け手が古いフレームとして捨てる)
#[derive(Default)]
struct Timeline {
    offset: u64,
    last: Option<u64>,
    rebase: bool,
}

impl Timeline {
    fn map(&mut self, ts: u64) -> u64 {
        if self.rebase {
            self.rebase = false;
            if let Some(last) = self.last {
                self.offset = last.wrapping_add(REBASE_STEP).wrapping_sub(ts);
            }
        }
        let out = ts.wrapping_add(self.offset);
        self.last = Some(out);
        out
    }
}

#[derive(Debug, PartialEq)]
pub enum InsertError {
    Full,
}

impl<V: Sink> Default for Hub<V> {
    fn default() -> Self {
        Self { viewers: BTreeMap::new(), gop: Vec::new(), timeline: Timeline::default() }
    }
}

impl<V: Sink> Hub<V> {
    pub fn len(&self) -> usize {
        self.viewers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.viewers.is_empty()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.viewers.contains_key(id)
    }

    /// 同じ id が居れば入れ替える (入り直し)。上限を超える新顔は断る
    pub fn insert(&mut self, id: &str, v: V) -> Result<(), InsertError> {
        if !self.viewers.contains_key(id) && self.viewers.len() >= MAX_VIEWERS {
            return Err(InsertError::Full);
        }
        self.viewers.insert(id.to_string(), Slot { v, started: false, phase: Phase::Waiting(None), rec: false, clock: Timeline::default() });
        Ok(())
    }

    /// 見る人を外す。最後の 1 人でも GOP は残す (次に来た人へすぐ流す)
    pub fn remove(&mut self, id: &str) -> Option<V> {
        self.viewers.remove(id).map(|s| s.v)
    }

    /// RTSP が切れた: 張り直した後の差分フレームを古い GOP や前のキーフレームに続けない。
    /// 映像を流している人も、張り直した後の最初のキーフレームから流し直す
    pub fn camera_lost(&mut self) {
        self.gop.clear();
        self.timeline.rebase = true;
        for slot in self.viewers.values_mut() {
            slot.started = false;
            if let Phase::Draining(p) = &mut slot.phase {
                p.queue.clear();
            }
        }
    }

    /// 次に繋がった人へすぐ流せる GOP (キーフレームから) を持っている
    #[cfg(test)]
    pub fn has_gop(&self) -> bool {
        !self.gop.is_empty()
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut V> {
        self.viewers.get_mut(id).map(|s| &mut s.v)
    }

    pub fn ids(&self) -> Vec<String> {
        self.viewers.keys().cloned().collect()
    }

    /// カメラからの 1 フレーム。GOP に足し、繋がっている全員へ配る。送れなかった人は外して返す
    pub fn on_frame(&mut self, mut f: Frame) -> Vec<(String, V, String)> {
        f.ts = self.timeline.map(f.ts);
        if f.key {
            self.gop.clear();
        }
        if !self.gop.is_empty() || f.key {
            if self.gop.len() >= MAX_GOP {
                self.gop.clear();
            } else {
                self.gop.push(f.clone());
            }
        }
        let mut failed = Vec::new();
        for (id, slot) in &mut self.viewers {
            if slot.rec {
                continue;
            }
            match &mut slot.phase {
                // 流し始める時に GOP ごと受け取る
                Phase::Waiting(_) => {}
                // 流している途中: 列の後ろへ (順番を崩さない)
                Phase::Draining(p) => p.push(&f),
                Phase::Live => {
                    if let Err(e) = deliver(&mut slot.v, &mut slot.started, &mut slot.clock, &f) {
                        failed.push((id.clone(), e));
                    }
                }
            }
        }
        self.take_failed(failed)
    }

    /// カメラの音 (PCMU 20ms) を、映像を流し始めた全員へ。送れない人は飛ばす (音が出ないだけ)
    pub fn on_audio(&mut self, pcmu: &[u8]) {
        for slot in self.viewers.values_mut().filter(|s| matches!(s.phase, Phase::Live) && !s.rec) {
            let _ = slot.v.write_audio(pcmu);
        }
    }

    /// viewer の状態が進んだあと (毎巡) に呼ぶ: 繋がってチャネルが開いた人 (か [`CHANNEL_WAIT`] 待った人) へ GOP を流し始め、
    /// 流している人へは続きを [`PACE_BYTES_PER_SEC`] の範囲で渡す。送れなかった人は外して返す
    pub fn flush_connected(&mut self, now: Instant) -> Flushed<V> {
        let mut out = Flushed { failed: Vec::new(), started: Vec::new() };
        let mut failed = Vec::new();
        for (id, slot) in &mut self.viewers {
            if let Phase::Waiting(since) = &mut slot.phase {
                if !slot.v.is_connected() {
                    continue;
                }
                let since = *since.get_or_insert(now);
                let channel_open = slot.v.channel_open();
                let waited = now.saturating_duration_since(since);
                if !channel_open && waited < CHANNEL_WAIT {
                    continue;
                }
                out.started.push(GopStart {
                    viewer_id: id.clone(),
                    frames: self.gop.len(),
                    bytes: self.gop.iter().map(|f| f.data.len()).sum(),
                    channel_open,
                    waited,
                });
                slot.started = false;
                slot.phase = Phase::Draining(Pacer::new(self.gop.iter().cloned().collect(), now));
            }
            let Phase::Draining(p) = &mut slot.phase else { continue };
            p.refill(now);
            while p.credit > 0 {
                let Some(f) = p.queue.pop_front() else { break };
                p.credit = p.credit.saturating_sub(f.data.len() as u64);
                if let Err(e) = deliver(&mut slot.v, &mut slot.started, &mut slot.clock, &f) {
                    failed.push((id.clone(), e));
                    break;
                }
            }
            if p.queue.is_empty() {
                slot.phase = Phase::Live;
            }
        }
        out.failed = self.take_failed(failed);
        out
    }

    /// 見る人 `id` の映像を録画の再生に切り替える (`on`) / カメラに戻す。繋がって流し始めた人だけ (それ以外は false)。
    /// 戻すときは今の GOP から流し直す。どちらも次のキーフレームから、時刻は前の続きで
    pub fn set_rec(&mut self, id: &str, on: bool, now: Instant) -> bool {
        let Some(slot) = self.viewers.get_mut(id) else { return false };
        if matches!(slot.phase, Phase::Waiting(_)) {
            return false;
        }
        slot.rec = on;
        slot.started = false;
        slot.clock.rebase = true;
        slot.phase = if on { Phase::Live } else { Phase::Draining(Pacer::new(self.gop.iter().cloned().collect(), now)) };
        true
    }

    /// 録画を再生している人へ 1 フレーム。再生していない人には渡さない。送れなければその人を外して返す
    pub fn on_rec_frame(&mut self, id: &str, f: &Frame) -> Option<(String, V, String)> {
        let slot = self.viewers.get_mut(id).filter(|s| s.rec)?;
        let e = deliver(&mut slot.v, &mut slot.started, &mut slot.clock, f).err()?;
        self.take_failed(vec![(id.to_string(), e)]).pop()
    }

    fn take_failed(&mut self, failed: Vec<(String, String)>) -> Vec<(String, V, String)> {
        failed
            .into_iter()
            .filter_map(|(id, e)| self.remove(&id).map(|v| (id, v, e)))
            .collect()
    }
}

fn deliver<V: Sink>(v: &mut V, started: &mut bool, clock: &mut Timeline, f: &Frame) -> Result<(), String> {
    if !*started && !f.key {
        return Ok(());
    }
    let out = Frame { ts: clock.map(f.ts), ..f.clone() };
    v.write(&out)?;
    *started = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        connected: bool,
        channel: bool,
        got: Vec<u64>,
        audio: usize,
        fail: bool,
    }

    impl Sink for Fake {
        fn is_connected(&self) -> bool {
            self.connected
        }
        fn channel_open(&self) -> bool {
            self.channel
        }
        fn write(&mut self, f: &Frame) -> Result<(), String> {
            if self.fail {
                return Err("boom".into());
            }
            self.got.push(f.ts);
            Ok(())
        }
        fn write_audio(&mut self, _: &[u8]) -> Result<(), String> {
            if self.fail {
                return Err("boom".into());
            }
            self.audio += 1;
            Ok(())
        }
    }

    fn frame(ts: u64, key: bool) -> Frame {
        Frame { key, ts, data: Arc::from(&[0u8][..]) }
    }

    fn sized(ts: u64, key: bool, len: usize) -> Frame {
        Frame { key, ts, data: Arc::from(vec![0u8; len]) }
    }

    /// 繋がってチャネルも開いた (今の見る側)
    fn connect(hub: &mut Hub<Fake>, id: &str) {
        let v = hub.get_mut(id).unwrap();
        v.connected = true;
        v.channel = true;
        assert!(hub.flush_connected(Instant::now()).failed.is_empty());
    }

    #[test]
    fn gop_waits_for_the_data_channel() {
        let t0 = Instant::now();
        let mut hub = Hub::default();
        for (ts, key) in [(1, true), (2, false)] {
            hub.on_frame(frame(ts, key));
        }
        hub.insert("a", Fake::default()).unwrap();
        hub.get_mut("a").unwrap().connected = true;
        // 繋がっただけ (SCTP はまだ): GOP も、その後のフレームも流さない
        assert!(hub.flush_connected(t0).started.is_empty());
        hub.on_frame(frame(3, false));
        assert!(hub.flush_connected(t0 + Duration::from_millis(1500)).started.is_empty());
        assert!(hub.get_mut("a").unwrap().got.is_empty());
        // チャネルが開いた: 繋がった時からの待ちと GOP の量を返して流し始める
        hub.get_mut("a").unwrap().channel = true;
        let f = hub.flush_connected(t0 + Duration::from_millis(1600));
        assert_eq!(
            f.started,
            [GopStart { viewer_id: "a".into(), frames: 3, bytes: 3, channel_open: true, waited: Duration::from_millis(1600) }]
        );
        assert_eq!(hub.get_mut("a").unwrap().got, [1, 2, 3]);
        hub.on_frame(frame(4, false));
        assert_eq!(hub.get_mut("a").unwrap().got, [1, 2, 3, 4]);
    }

    #[test]
    fn gop_flows_after_channel_wait_without_a_channel() {
        // データチャネルを開かない古い見る側: 繋がってから CHANNEL_WAIT たったら流す
        let t0 = Instant::now();
        let mut hub = Hub::default();
        hub.on_frame(frame(1, true));
        hub.insert("a", Fake::default()).unwrap();
        hub.get_mut("a").unwrap().connected = true;
        assert!(hub.flush_connected(t0).started.is_empty());
        assert!(hub.flush_connected(t0 + CHANNEL_WAIT - Duration::from_millis(1)).started.is_empty());
        assert!(hub.get_mut("a").unwrap().got.is_empty());
        let f = hub.flush_connected(t0 + CHANNEL_WAIT);
        assert_eq!(f.started.len(), 1);
        assert!(!f.started[0].channel_open);
        assert_eq!(f.started[0].waited, CHANNEL_WAIT);
        assert_eq!(hub.get_mut("a").unwrap().got, [1]);
    }

    #[test]
    fn gop_is_paced_and_new_frames_queue_behind_it() {
        let t0 = Instant::now();
        let mut hub = Hub::default();
        // 40 KB の IDR + 10 KB × 9。バケツ (64 KB) では一度に流しきれない
        hub.on_frame(sized(0, true, 40_000));
        for ts in 1..10 {
            hub.on_frame(sized(ts, false, 10_000));
        }
        hub.insert("a", Fake::default()).unwrap();
        connect_at(&mut hub, "a", t0);
        // 64 KB ぶん (IDR + 3 枚。4 枚目でバケツが空になる)
        assert_eq!(hub.get_mut("a").unwrap().got, [0, 1, 2, 3]);
        // 流している間に来たフレームは列の後ろ (先に飛ばして渡さない)
        hub.on_frame(sized(10, false, 10_000));
        assert_eq!(hub.get_mut("a").unwrap().got.len(), 4);
        // 同じ時刻ではもう流さない。20 ms で 20 KB (= 2 枚) ぶん溜まる
        hub.flush_connected(t0);
        assert_eq!(hub.get_mut("a").unwrap().got.len(), 4);
        hub.flush_connected(t0 + Duration::from_millis(20));
        assert_eq!(hub.get_mut("a").unwrap().got, [0, 1, 2, 3, 4, 5]);
        // 追いついたら以後はそのまま渡す。音声も追いついてから
        hub.on_audio(&[0xff; 160]);
        assert_eq!(hub.get_mut("a").unwrap().audio, 0);
        hub.flush_connected(t0 + Duration::from_secs(1));
        assert_eq!(hub.get_mut("a").unwrap().got, (0..=10).collect::<Vec<_>>());
        hub.on_frame(sized(11, false, 10_000));
        hub.on_audio(&[0xff; 160]);
        assert_eq!(hub.get_mut("a").unwrap().got.last(), Some(&11));
        assert_eq!(hub.get_mut("a").unwrap().audio, 1);
    }

    #[test]
    fn key_frame_while_draining_drops_the_old_backlog() {
        let t0 = Instant::now();
        let mut hub = Hub::default();
        hub.on_frame(sized(0, true, 60_000));
        hub.on_frame(sized(1, false, 30_000));
        hub.on_frame(sized(2, false, 30_000));
        hub.insert("a", Fake::default()).unwrap();
        connect_at(&mut hub, "a", t0);
        assert_eq!(hub.get_mut("a").unwrap().got, [0, 1]);
        // まだ 2 が残っている間に IDR: 2 は捨てて IDR から
        hub.on_frame(sized(3, true, 10_000));
        hub.flush_connected(t0 + Duration::from_secs(1));
        assert_eq!(hub.get_mut("a").unwrap().got, [0, 1, 3]);
    }

    fn connect_at(hub: &mut Hub<Fake>, id: &str, now: Instant) {
        let v = hub.get_mut(id).unwrap();
        v.connected = true;
        v.channel = true;
        let f = hub.flush_connected(now);
        assert!(f.failed.is_empty());
        assert_eq!(f.started.len(), 1);
    }

    #[test]
    fn two_viewers_get_the_same_frames() {
        let mut hub = Hub::default();
        hub.insert("a", Fake::default()).unwrap();
        hub.insert("b", Fake::default()).unwrap();
        connect(&mut hub, "a");
        connect(&mut hub, "b");
        for (ts, key) in [(1, true), (2, false), (3, false)] {
            assert!(hub.on_frame(frame(ts, key)).is_empty());
        }
        assert_eq!(hub.get_mut("a").unwrap().got, [1, 2, 3]);
        assert_eq!(hub.get_mut("b").unwrap().got, [1, 2, 3]);
    }

    #[test]
    fn late_joiner_gets_gop_from_last_key_first() {
        let mut hub = Hub::default();
        hub.insert("a", Fake::default()).unwrap();
        connect(&mut hub, "a");
        for (ts, key) in [(1, true), (2, false), (3, true), (4, false)] {
            hub.on_frame(frame(ts, key));
        }
        hub.insert("b", Fake::default()).unwrap();
        // 繋がるまでは何も渡さない
        hub.on_frame(frame(5, false));
        assert!(hub.get_mut("b").unwrap().got.is_empty());
        connect(&mut hub, "b");
        hub.on_frame(frame(6, false));
        assert_eq!(hub.get_mut("b").unwrap().got, [3, 4, 5, 6]);
        assert_eq!(hub.get_mut("a").unwrap().got, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn joiner_without_gop_waits_for_next_key() {
        let mut hub = Hub::default();
        hub.insert("a", Fake::default()).unwrap();
        connect(&mut hub, "a");
        hub.on_frame(frame(1, false)); // まだキーフレームが来ていない
        hub.on_frame(frame(2, true));
        hub.on_frame(frame(3, false));
        assert_eq!(hub.get_mut("a").unwrap().got, [2, 3]);
    }

    #[test]
    fn one_viewer_failing_or_leaving_does_not_affect_the_other() {
        let mut hub = Hub::default();
        hub.insert("a", Fake::default()).unwrap();
        hub.insert("b", Fake::default()).unwrap();
        connect(&mut hub, "a");
        connect(&mut hub, "b");
        hub.on_frame(frame(1, true));
        hub.get_mut("b").unwrap().fail = true;
        let failed = hub.on_frame(frame(2, false));
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0, "b");
        hub.on_frame(frame(3, false));
        assert_eq!(hub.get_mut("a").unwrap().got, [1, 2, 3]);

        hub.insert("c", Fake::default()).unwrap();
        connect(&mut hub, "c");
        assert!(hub.remove("c").is_some());
        hub.on_frame(frame(4, false));
        assert_eq!(hub.get_mut("a").unwrap().got, [1, 2, 3, 4]);
        assert_eq!(hub.len(), 1);
    }

    #[test]
    fn audio_goes_to_connected_viewers_and_failures_do_not_drop() {
        let mut hub = Hub::default();
        hub.insert("a", Fake::default()).unwrap();
        hub.insert("b", Fake::default()).unwrap();
        hub.insert("c", Fake::default()).unwrap();
        connect(&mut hub, "a");
        connect(&mut hub, "b");
        hub.get_mut("b").unwrap().fail = true;
        hub.on_audio(&[0xff; 160]);
        hub.on_audio(&[0xff; 160]);
        assert_eq!(hub.get_mut("a").unwrap().audio, 2);
        assert_eq!(hub.get_mut("c").unwrap().audio, 0); // まだ繋がっていない
        assert_eq!(hub.len(), 3);
    }

    #[test]
    fn limit_and_reinsert() {
        let mut hub = Hub::default();
        for id in ["a", "b", "c", "d"] {
            hub.insert(id, Fake::default()).unwrap();
        }
        assert_eq!(hub.insert("e", Fake::default()), Err(InsertError::Full));
        // 居る人の入り直しは上限に数えない
        hub.insert("a", Fake::default()).unwrap();
        assert_eq!(hub.len(), MAX_VIEWERS);
        assert!(hub.remove("zzz").is_none());
    }

    #[test]
    fn gop_survives_when_nobody_watches() {
        // RTSP は見る人が居なくても流れ続ける。最初の 1 人は繋がった瞬間に直近の GOP (先頭はキーフレーム) を受け取る
        let mut hub: Hub<Fake> = Hub::default();
        for (ts, key) in [(1, true), (2, false), (3, true), (4, false), (5, false)] {
            assert!(hub.on_frame(frame(ts, key)).is_empty());
        }
        assert!(hub.has_gop());
        hub.insert("a", Fake::default()).unwrap();
        connect(&mut hub, "a");
        assert_eq!(hub.get_mut("a").unwrap().got, [3, 4, 5]);
        // 最後の 1 人が離れても GOP は残り、次の人もすぐ受け取る
        hub.remove("a");
        assert!(hub.is_empty() && hub.has_gop());
        hub.on_frame(frame(6, false));
        hub.insert("b", Fake::default()).unwrap();
        connect(&mut hub, "b");
        assert_eq!(hub.get_mut("b").unwrap().got, [3, 4, 5, 6]);
    }

    #[test]
    fn timestamps_continue_across_reconnect() {
        let mut hub = Hub::default();
        hub.insert("a", Fake::default()).unwrap();
        connect(&mut hub, "a");
        hub.on_frame(frame(90_000, true));
        hub.on_frame(frame(96_000, false));
        // 張り直し: カメラの時刻は 0 から
        hub.camera_lost();
        hub.on_frame(frame(0, true));
        hub.on_frame(frame(6_000, false));
        assert_eq!(hub.get_mut("a").unwrap().got, [90_000, 96_000, 99_000, 105_000]);
    }

    #[test]
    fn camera_lost_drops_gop_and_waits_for_next_key() {
        let mut hub = Hub::default();
        hub.insert("a", Fake::default()).unwrap();
        connect(&mut hub, "a");
        hub.on_frame(frame(1, true));
        hub.on_frame(frame(2, false));
        hub.camera_lost();
        assert!(!hub.has_gop());
        // 張り直した後の差分フレームは前の続きとして流さない
        hub.on_frame(frame(10, false));
        hub.on_frame(frame(11, true));
        hub.on_frame(frame(12, false));
        // 時刻は前の続き (張り直し後の最初の 10 が 2 の 3000 後) に付け替わる
        assert_eq!(hub.get_mut("a").unwrap().got, [1, 2, 3003, 3004]);
        // 切れている間に来た人には古い GOP を流さない
        hub.camera_lost();
        hub.insert("b", Fake::default()).unwrap();
        connect(&mut hub, "b");
        assert!(hub.get_mut("b").unwrap().got.is_empty());
    }

    #[test]
    fn rec_switches_one_viewer_and_keeps_time_moving_forward() {
        let t0 = Instant::now();
        let mut hub = Hub::default();
        for id in ["a", "b"] {
            hub.insert(id, Fake::default()).unwrap();
        }
        // 繋がる前は切り替えない
        assert!(!hub.set_rec("a", true, t0));
        hub.on_frame(frame(100, true));
        connect(&mut hub, "a");
        connect(&mut hub, "b");
        assert!(hub.set_rec("a", true, t0));
        assert!(!hub.set_rec("x", true, t0));
        // カメラのフレームと音は b だけへ。録画のフレームは a だけへ (キーフレームから。時刻は a の前の続き)
        hub.on_frame(frame(200, false));
        hub.on_audio(&[0; 160]);
        assert!(hub.on_rec_frame("a", &frame(5_000, false)).is_none());
        assert!(hub.on_rec_frame("a", &frame(5_090, true)).is_none());
        assert!(hub.on_rec_frame("a", &frame(5_180, false)).is_none());
        assert!(hub.on_rec_frame("b", &frame(9, true)).is_none());
        assert_eq!(hub.get_mut("a").unwrap().got, [100, 100 + REBASE_STEP, 100 + REBASE_STEP + 90]);
        assert_eq!(hub.get_mut("a").unwrap().audio, 0);
        assert_eq!(hub.get_mut("b").unwrap().got, [100, 200]);
        assert_eq!(hub.get_mut("b").unwrap().audio, 1);

        // カメラに戻す: 今の GOP から流し直し、時刻は a の前の続き
        assert!(hub.set_rec("a", false, t0));
        assert!(hub.flush_connected(t0).failed.is_empty());
        let last = 100 + REBASE_STEP + 90;
        assert_eq!(hub.get_mut("a").unwrap().got[3..], [last + REBASE_STEP, last + REBASE_STEP + 100]);
        hub.on_frame(frame(300, false));
        assert_eq!(*hub.get_mut("a").unwrap().got.last().unwrap(), last + REBASE_STEP + 200);

        // 録画のフレームを送れなかった人は外す
        assert!(hub.set_rec("b", true, t0));
        hub.get_mut("b").unwrap().fail = true;
        let (id, _, e) = hub.on_rec_frame("b", &frame(1, true)).unwrap();
        assert_eq!((id.as_str(), e.as_str()), ("b", "boom"));
        assert!(!hub.contains("b"));
    }
}
