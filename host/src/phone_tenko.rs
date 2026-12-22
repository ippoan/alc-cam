//! 携帯で点呼 (0.5.28〜、Refs ippoan/alc-app#1237): 点呼の画面がつながっている間、ビーコン (呼び) を出し続け、
//! 机の上の携帯の答えを 1 秒ごとにまとめて返す。拡張がこのためだけに host を起動する (カメラの host とは別のプロセス)。
//!
//! 電波は company 0xFFFF の manufacturer data:
//! - 呼び: `"ALCT"` + 値 8 バイト
//! - 答え: `"ALCR"` + 状態 1 + 乱数 4 + 署名 12 = 21 バイト
//!
//! 値はサーバーが 1 分ごとに替え、画面が期限 (`until_ms`) を付けて渡す。期限を過ぎたら自分で止める。
//! 署名の検算はしない (鍵はここに来ない。サーバーの仕事)。形が答えの物だけを数える。
//!
//! ここは OS に依らない部分 (期限・差し替え・まとめ方・止まったときのやり直し)。BLE は [`Radio`] の向こう (`phone_tenko/win.rs`)。

// 電波を受ける側は Windows (64 ビット) でだけ使う
#![cfg_attr(not(all(windows, not(target_vendor = "win7"))), allow(dead_code))]

use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::native::{Out, PhoneAnswer};

#[cfg(all(windows, not(target_vendor = "win7")))]
#[path = "phone_tenko/win.rs"]
mod ble;
#[cfg(not(all(windows, not(target_vendor = "win7"))))]
#[path = "phone_tenko/off.rs"]
mod ble;

/// 呼び・答えの manufacturer data の company id
const COMPANY_ID: u16 = 0xFFFF;
const CALL_MAGIC: &[u8; 4] = b"ALCT";
const ANSWER_MAGIC: &[u8; 4] = b"ALCR";
/// 頭の後ろ (状態 1 + 乱数 4 + 署名 12)
const ANSWER_BODY: usize = 17;

const OFF: &str = "Bluetooth がオフです";
const EXPIRED: &str = "ビーコンの値の期限が切れました";
const RESUMED: &str = "スリープから戻ったので、ビーコンを出し直しました";
const RESUMED_EXPIRED: &str = "スリープから戻りました。ビーコンの値の期限が切れています";
const NOT_STARTED: &str = "ビーコン (BLE の広告) を始められませんでした";
const BAD_VALUE: &str = "ビーコンの値の形が違います";

/// 答えをまとめて返す間隔
const REPORT_EVERY: Duration = Duration::from_secs(1);
/// 止まったビーコンを出し直す間隔
const RETRY_EVERY: Duration = Duration::from_secs(5);
/// 始まるのを待つ長さ (これを過ぎたら止まったものとして出し直す)
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// 値を替えてからこの間は、前の値への答えかもしれない
const PREV_MS: u64 = 15_000;
/// 巡 (0.1 秒ごと) の間に時計がこれだけ飛んだら、スリープから戻った
const SLEEP_GAP_MS: u64 = 30_000;

pub fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// 受けた答え 1 つ
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Received {
    answer: [u8; ANSWER_BODY],
    /// dBm
    rssi: i32,
    at_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RadioStatus {
    Starting,
    On,
    /// 止まった (日本語の理由)
    Down(String),
}

/// 呼びを出しながら受ける
pub trait Radio {
    /// 出し始める。既に出していれば中身を差し替える (受信は続ける)
    fn start(&mut self, payload: &[u8]) -> Result<(), String>;
    fn stop(&mut self);
    fn status(&self) -> RadioStatus;
    /// 前回から受けた答え
    fn drain(&mut self) -> Vec<Received>;
}

/// `phone_tenko_status` の答え
pub fn status(id: String) -> Out {
    let (supported, message) = ble::supported();
    Out::PhoneTenkoStatus { id, supported, message }
}

/// 受けた manufacturer data 1 つ → 頭を除いた中身。答えでなければ None
fn parse_answer(company_id: u16, data: &[u8]) -> Option<[u8; ANSWER_BODY]> {
    if company_id != COMPANY_ID {
        return None;
    }
    data.strip_prefix(ANSWER_MAGIC)?.try_into().ok()
}

/// 16 桁の 16 進 → 8 バイト
fn parse_value(s: &str) -> Option<[u8; 8]> {
    if s.len() != 16 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(u64::from_str_radix(s, 16).ok()?.to_be_bytes())
}

fn call_payload(value: &[u8; 8]) -> Vec<u8> {
    [CALL_MAGIC.as_slice(), value].concat()
}

/// 小文字の 16 進
fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 中央値 (偶数個なら弱いほう。机の上と言いすぎない)
fn median(rssi: &mut [i32]) -> i32 {
    rssi.sort_unstable();
    rssi[(rssi.len() - 1) / 2]
}

/// 1 秒ぶんのまとめ。鍵は (出していた値, 答え)
#[derive(Default)]
struct Tally(BTreeMap<([u8; 8], [u8; ANSWER_BODY]), Heard>);

#[derive(Default)]
struct Heard {
    prev: Option<[u8; 8]>,
    rssi: Vec<i32>,
    last_ms: u64,
}

impl Tally {
    fn add(&mut self, value: [u8; 8], prev: Option<[u8; 8]>, r: &Received) {
        let h = self.0.entry((value, r.answer)).or_default();
        h.prev = h.prev.or(prev);
        h.rssi.push(r.rssi);
        h.last_ms = h.last_ms.max(r.at_ms);
    }

    fn take(&mut self) -> Vec<PhoneAnswer> {
        std::mem::take(&mut self.0)
            .into_iter()
            .map(|((value, a), mut h)| PhoneAnswer {
                value: hex(&value),
                prev_value: h.prev.map(|p| hex(&p)),
                status: a[0],
                nonce: hex(&a[1..5]),
                mac: hex(&a[5..]),
                count: h.rssi.len() as u32,
                rssi: median(&mut h.rssi),
                last_ms: h.last_ms,
            })
            .collect()
    }
}

/// 今の時刻。`mono` は間隔、`ms` (unix ミリ秒) は期限・スリープの検出に使う
#[derive(Clone, Copy)]
pub struct Now {
    pub mono: Instant,
    pub ms: u64,
}

impl Now {
    pub fn current() -> Now {
        Now { mono: Instant::now(), ms: unix_ms() }
    }
}

#[derive(Clone, Copy)]
enum Phase {
    /// 値が無い・期限切れ
    Idle,
    /// 出している (`since` から)。`started` は Radio が On になった。`resumed` はスリープの後の出し直し
    Running { since: Instant, started: bool, resumed: bool },
    /// 止まった。`retry` に出し直す
    Failed { retry: Instant },
}

pub struct Tenko<R: Radio = ble::Ble> {
    radio: R,
    phase: Phase,
    /// 出している (出そうとしている) 値と期限
    beacon: Option<([u8; 8], u64)>,
    /// 前の値と、それをやめた時刻
    prev: Option<([u8; 8], u64)>,
    tally: Tally,
    next_report: Instant,
    last_ms: u64,
    /// 最後に返した state (同じ物は繰り返さない)
    told: Option<(bool, Option<String>)>,
}

impl Tenko {
    pub fn new(now: Now) -> Tenko {
        Tenko::with(Default::default(), now)
    }
}

impl<R: Radio> Tenko<R> {
    fn with(radio: R, now: Now) -> Tenko<R> {
        Tenko { radio, phase: Phase::Idle, beacon: None, prev: None, tally: Tally::default(), next_report: now.mono + REPORT_EVERY, last_ms: now.ms, told: None }
    }

    /// 画面から来た値 (差し替えも同じ)。形が違えば今の値のまま
    pub fn beacon(&mut self, value: &str, until_ms: u64, now: Now) -> Vec<Out> {
        let Some(value) = parse_value(value) else {
            let on = self.is_told_on();
            return vec![Out::State { on, message: Some(BAD_VALUE.into()) }];
        };
        // 差し替えの前に受けた分を、前の値のものとして数える (スリープ・期限もここで片付く)
        let mut out = self.poll(now);
        if until_ms <= now.ms {
            self.expire(EXPIRED, now, &mut out);
            return out;
        }
        let same = self.beacon.is_some_and(|(v, _)| v == value);
        if let (Some((old, _)), false) = (self.beacon, same) {
            self.prev = Some((old, now.ms));
        }
        self.beacon = Some((value, until_ms));
        if !same || !matches!(self.phase, Phase::Running { .. }) {
            self.start(now, &mut out);
        }
        out
    }

    /// 巡ごと (0.1 秒くらい)
    pub fn poll(&mut self, now: Now) -> Vec<Out> {
        let mut out = Vec::new();
        self.collect();
        let slept = now.ms.saturating_sub(self.last_ms) >= SLEEP_GAP_MS;
        self.last_ms = now.ms;

        if self.beacon.is_some_and(|(_, until)| until <= now.ms) {
            self.expire(if slept { RESUMED_EXPIRED } else { EXPIRED }, now, &mut out);
        } else if slept && self.beacon.is_some() {
            // 戻った後は、電波が止まったままでも「出している」と見えることがあるので、受信ごと作り直す
            self.radio.stop();
            self.start(now, &mut out);
            if let Phase::Running { resumed, .. } = &mut self.phase {
                *resumed = true;
            }
        }

        match self.phase {
            Phase::Idle => {}
            Phase::Failed { retry } => {
                if now.mono >= retry {
                    self.start(now, &mut out);
                }
            }
            Phase::Running { since, started, resumed } => match self.radio.status() {
                RadioStatus::On => {
                    if !started {
                        self.phase = Phase::Running { since, started: true, resumed: false };
                        // 値の差し替えだけなら、on のまま何も言わない
                        if resumed || !self.is_told_on() {
                            self.tell(true, resumed.then(|| RESUMED.into()), &mut out);
                        }
                    }
                }
                RadioStatus::Starting if started || now.mono.duration_since(since) < START_TIMEOUT => {}
                RadioStatus::Starting => self.fail(NOT_STARTED.into(), now, &mut out),
                RadioStatus::Down(message) => self.fail(message, now, &mut out),
            },
        }

        // 出している間は、答えが無くても 1 秒ごとに返す (画面が「動いている」と分かる)
        if matches!(self.phase, Phase::Running { started: true, .. }) && now.mono >= self.next_report {
            self.next_report = now.mono + REPORT_EVERY;
            out.push(Out::Heard { answers: self.tally.take() });
        }
        out
    }

    /// 受けた答えを、今の値 (替えてから 15 秒は前の値も) に付けて数える
    fn collect(&mut self) {
        let got = self.radio.drain();
        let Some((value, _)) = self.beacon else { return };
        for r in &got {
            let prev = self.prev.filter(|(v, at)| *v != value && r.at_ms < at + PREV_MS).map(|(v, _)| v);
            self.tally.add(value, prev, r);
        }
    }

    /// 今の値で出し始める (出していれば差し替える)
    fn start(&mut self, now: Now, out: &mut Vec<Out>) {
        let Some((value, _)) = self.beacon else { return };
        // 戻った直後に値が替わっても、「スリープから戻った」は伝える
        let resumed = matches!(self.phase, Phase::Running { resumed: true, .. });
        match self.radio.start(&call_payload(&value)) {
            Ok(()) => self.phase = Phase::Running { since: now.mono, started: false, resumed },
            Err(message) => self.fail(message, now, out),
        }
    }

    fn fail(&mut self, message: String, now: Now, out: &mut Vec<Out>) {
        self.radio.stop();
        self.phase = Phase::Failed { retry: now.mono + RETRY_EVERY };
        self.flush(out);
        self.tell(false, Some(message), out);
    }

    /// 値の期限が切れた: 次の値が来るまで止める
    fn expire(&mut self, message: &str, now: Now, out: &mut Vec<Out>) {
        self.radio.stop();
        self.phase = Phase::Idle;
        if let Some((old, until)) = self.beacon.take() {
            self.prev = Some((old, until.min(now.ms)));
        }
        self.flush(out);
        self.tell(false, Some(message.into()), out);
    }

    /// 止める前に受けていた分を返す
    fn flush(&mut self, out: &mut Vec<Out>) {
        let answers = self.tally.take();
        if !answers.is_empty() {
            out.push(Out::Heard { answers });
        }
    }

    fn is_told_on(&self) -> bool {
        matches!(self.told, Some((true, _)))
    }

    fn tell(&mut self, on: bool, message: Option<String>, out: &mut Vec<Out>) {
        let state = (on, message);
        if self.told.as_ref() != Some(&state) {
            out.push(Out::State { on, message: state.1.clone() });
            self.told = Some(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V1: &str = "0011223344556677";
    const V2: &str = "8899aabbccddeeff";
    const T0: u64 = 1_800_000_000_000;

    /// 偽の電波。`status` は start すると `next` になる
    struct Fake {
        started: Vec<Vec<u8>>,
        stops: u32,
        refuse: Option<String>,
        next: RadioStatus,
        status: RadioStatus,
        got: Vec<Received>,
    }

    impl Radio for Fake {
        fn start(&mut self, payload: &[u8]) -> Result<(), String> {
            if let Some(e) = &self.refuse {
                return Err(e.clone());
            }
            self.started.push(payload.to_vec());
            self.status = self.next.clone();
            Ok(())
        }
        fn stop(&mut self) {
            self.stops += 1;
            self.status = RadioStatus::Down("止めた".into());
        }
        fn status(&self) -> RadioStatus {
            self.status.clone()
        }
        fn drain(&mut self) -> Vec<Received> {
            std::mem::take(&mut self.got)
        }
    }

    struct Bench {
        t: Tenko<Fake>,
        mono: Instant,
    }

    impl Bench {
        fn new() -> Bench {
            let mono = Instant::now();
            let radio = Fake { started: vec![], stops: 0, refuse: None, next: RadioStatus::On, status: RadioStatus::Down("まだ".into()), got: vec![] };
            Bench { t: Tenko::with(radio, Now { mono, ms: T0 }), mono }
        }
        /// 始めから `ms` 後
        fn at(&self, ms: u64) -> Now {
            Now { mono: self.mono + Duration::from_millis(ms), ms: T0 + ms }
        }
        fn beacon(&mut self, value: &str, until: u64, ms: u64) -> Vec<Out> {
            let now = self.at(ms);
            self.t.beacon(value, T0 + until, now)
        }
        fn poll(&mut self, ms: u64) -> Vec<Out> {
            let now = self.at(ms);
            self.t.poll(now)
        }
        fn hear(&mut self, answer: [u8; ANSWER_BODY], rssi: i32, ms: u64) {
            self.t.radio.got.push(Received { answer, rssi, at_ms: T0 + ms });
        }
    }

    fn answer(nonce: u8) -> [u8; ANSWER_BODY] {
        let mut a = [0xAB; ANSWER_BODY];
        a[0] = 0x80 | 66;
        a[1..5].fill(nonce);
        a
    }

    fn state(on: bool, message: Option<&str>) -> Out {
        Out::State { on, message: message.map(Into::into) }
    }

    fn answers(out: Vec<Out>) -> Vec<PhoneAnswer> {
        out.into_iter().filter_map(|m| if let Out::Heard { answers } = m { Some(answers) } else { None }).flatten().collect()
    }

    #[test]
    fn only_21_byte_answers_count() {
        let mut data = b"ALCR".to_vec();
        data.extend(answer(1));
        assert_eq!(data.len(), 21);
        assert_eq!(parse_answer(0xFFFF, &data), Some(answer(1)));
        assert_eq!(parse_answer(0x004C, &data), None, "company が違う");
        assert_eq!(parse_answer(0xFFFF, &data[..20]), None, "短い");
        assert_eq!(parse_answer(0xFFFF, &[&data[..], &[0]].concat()), None, "長い");
        assert_eq!(parse_answer(0xFFFF, b"ALCR"), None);
        // スマホでログインの答えと、呼びそのもの
        for magic in [b"ALCP", b"ALCT", b"ALCQ"] {
            assert_eq!(parse_answer(0xFFFF, &[magic.as_slice(), &answer(1)].concat()), None);
        }
    }

    #[test]
    fn value_is_16_hex_digits() {
        assert_eq!(parse_value(V1), Some([0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]));
        assert_eq!(parse_value("8899AABBCCDDEEFF"), parse_value(V2));
        for bad in ["", "001122334455667", "00112233445566778", "+011223344556677", "001122334455667g", "あいうえおa"] {
            assert_eq!(parse_value(bad), None, "{bad}");
        }
        assert_eq!(call_payload(&parse_value(V1).unwrap()), b"ALCT\x00\x11\x22\x33\x44\x55\x66\x77");
    }

    #[test]
    fn starts_and_reports_every_second() {
        let mut b = Bench::new();
        assert_eq!(b.beacon(V1, 60_000, 0), vec![]);
        assert_eq!(b.t.radio.started.len(), 1);
        assert_eq!(b.poll(100), vec![state(true, None)]);
        for (rssi, ms) in [(-60, 200), (-40, 300), (-50, 400), (-90, 500)] {
            b.hear(answer(1), rssi, ms);
        }
        b.hear(answer(2), -70, 450);
        assert_eq!(b.poll(900), vec![], "1 秒まではためる");
        let got = answers(b.poll(1_000));
        let want = PhoneAnswer {
            value: V1.into(),
            prev_value: None,
            status: 0x80 | 66,
            nonce: "01010101".into(),
            mac: "ab".repeat(12),
            count: 4,
            rssi: -60,
            last_ms: T0 + 500,
        };
        assert_eq!(got, vec![want.clone(), PhoneAnswer { nonce: "02020202".into(), count: 1, rssi: -70, last_ms: T0 + 450, ..want }]);
        // 次の 1 秒は数え直し。答えが無くても空で返す
        assert_eq!(b.poll(1_900), vec![]);
        assert_eq!(b.poll(2_000), vec![Out::Heard { answers: vec![] }]);
    }

    #[test]
    fn swap_keeps_running_and_adds_prev_value_for_15_seconds() {
        let mut b = Bench::new();
        b.beacon(V1, 60_000, 0);
        b.poll(100);
        // 同じ値の送り直しは期限を延ばすだけ
        b.beacon(V1, 90_000, 200);
        assert_eq!(b.t.radio.started.len(), 1);
        // 差し替えの前に受けた分は前の値のもの
        b.hear(answer(1), -50, 400);
        assert_eq!(b.beacon(V2, 120_000, 500), vec![]);
        assert_eq!(b.t.radio.started, vec![call_payload(&parse_value(V1).unwrap()), call_payload(&parse_value(V2).unwrap())]);
        assert_eq!(b.t.radio.stops, 0, "受信は止めない");
        b.hear(answer(1), -50, 600);
        let got: Vec<_> = answers(b.poll(1_000)).into_iter().chain(answers(b.poll(1_100))).map(|a| (a.value, a.prev_value)).collect();
        assert_eq!(got, vec![(V1.into(), None), (V2.into(), Some(V1.into()))]);
        b.hear(answer(1), -50, 15_499);
        assert_eq!(answers(b.poll(15_499))[0].prev_value.as_deref(), Some(V1));
        b.hear(answer(1), -50, 15_500);
        assert_eq!(answers(b.poll(16_500))[0].prev_value, None);
    }

    #[test]
    fn stops_by_itself_when_the_value_expires() {
        let mut b = Bench::new();
        b.beacon(V1, 5_000, 0);
        b.poll(100);
        b.poll(4_100);
        b.hear(answer(1), -50, 4_900);
        let out = b.poll(5_000);
        assert_eq!(b.t.radio.stops, 1);
        assert_eq!(out.last(), Some(&state(false, Some(EXPIRED))));
        assert_eq!(answers(out).len(), 1, "止める前に受けた分は返す");
        // 止めた後は、受けても数えず、出し直さない
        b.hear(answer(1), -50, 5_500);
        assert_eq!(b.poll(20_000), vec![]);
        assert_eq!(b.t.radio.started.len(), 1);
        // 期限の過ぎた値は出さない
        assert_eq!(b.beacon(V2, 20_000, 20_000), vec![]);
        assert_eq!(b.t.radio.started.len(), 1);
        // 新しい値で戻る
        b.beacon(V2, 60_000, 20_100);
        assert_eq!(b.poll(20_200), vec![state(true, None), Out::Heard { answers: vec![] }]);
    }

    #[test]
    fn bad_value_keeps_the_current_beacon() {
        let mut b = Bench::new();
        assert_eq!(b.beacon("zz", 60_000, 0), vec![state(false, Some(BAD_VALUE))]);
        b.beacon(V1, 60_000, 0);
        b.poll(100);
        assert_eq!(b.beacon("zz", 60_000, 200), vec![state(true, Some(BAD_VALUE))]);
        assert_eq!((b.t.radio.started.len(), b.t.radio.stops), (1, 0));
    }

    #[test]
    fn tells_why_it_stopped_and_retries() {
        let mut b = Bench::new();
        b.t.radio.refuse = Some(OFF.into());
        assert_eq!(b.beacon(V1, 60_000, 0), vec![state(false, Some(OFF))]);
        assert_eq!(b.poll(5_000), vec![], "同じ理由は繰り返さない");
        b.t.radio.refuse = None;
        b.poll(9_000);
        assert_eq!(b.t.radio.started.len(), 0, "5 秒おき");
        b.poll(10_000);
        assert_eq!(b.t.radio.started.len(), 1);
        assert_eq!(b.poll(10_100)[0], state(true, None));
        // 出している途中で中断した
        b.t.radio.status = RadioStatus::Down("中断".into());
        assert_eq!(b.poll(10_200), vec![state(false, Some("中断"))]);
        b.poll(15_200);
        assert_eq!(b.poll(15_300)[0], state(true, None));
    }

    #[test]
    fn gives_up_when_the_radio_never_starts() {
        let mut b = Bench::new();
        b.t.radio.next = RadioStatus::Starting;
        b.beacon(V1, 60_000, 0);
        assert_eq!(b.poll(9_900), vec![]);
        assert_eq!(b.poll(10_000), vec![state(false, Some(NOT_STARTED))]);
    }

    #[test]
    fn restarts_after_sleep() {
        let mut b = Bench::new();
        b.beacon(V1, 300_000, 0);
        b.poll(100);
        // 29.9 秒の遅れはスリープと見ない
        b.poll(30_000);
        assert_eq!(b.t.radio.started.len(), 1);
        assert_eq!(b.poll(60_000)[0], state(true, Some(RESUMED)));
        assert_eq!((b.t.radio.started.len(), b.t.radio.stops), (2, 1));
        // 期限も切れていれば、出し直さずにその旨を返す
        assert_eq!(b.poll(400_000), vec![state(false, Some(RESUMED_EXPIRED))]);
        assert_eq!(b.t.radio.started.len(), 2);
    }

    #[cfg(not(windows))]
    #[test]
    fn unsupported_host_says_so() {
        assert!(matches!(status("s1".into()), Out::PhoneTenkoStatus { supported: false, message: Some(_), .. }));
        let now = Now { mono: Instant::now(), ms: T0 };
        assert!(matches!(Tenko::new(now).beacon(V1, T0 + 1_000, now)[..], [Out::State { on: false, message: Some(_) }]));
    }
}
