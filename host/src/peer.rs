//! 見る人 1 人ぶんの WebRTC (str0m)。UDP は 1 人に 1 本。カメラの受信は持たない (`hub` が束ねて配る)。
//! カメラ中継規約どおり、映像は H.264 パススルー・non-trickle の offer (候補は offer に全部入れる)。
//! STUN は見る人の UDP の写し (`try_clone`) で別スレッドが引き、結果が来てから offer を作る (0.4.8〜)。
//! main の巡を止めない (既に見ている人の映像・ICE を STUN の待ち (最大 1.5 秒) で止めない)。
//! srflx 候補は NAT がローカルの port ごとに付けた対応なので、必ずこの見る人の UDP 自身で引く。
//! 音声は PCMU (8kHz) の sendrecv を 1 本: カメラのマイクを全員へ、話している人の声をカメラのスピーカーへ (`talk.rs`)。
//! 映像と同じ stream id にするので、古い見る側 (`event.streams[0]` を video に付けるだけ) も映像はそのまま出る。
//! 首振り・通話・自己更新の合図用にデータチャネル `ptz` を 1 本だけ offer に足す (中身は JSON 文字列。`ptz.rs` / `talk.rs` / `remote.rs`)。
//! リモートポインタ用にデータチャネル `pointer` をもう 1 本足す (見る側 → host だけ。中身は `cam_pointer::parse`、0.5.1〜)。
//! `pointer` を知らない見る側はラベルで捨てる (alc-app も viewer.html も `ptz` だけを拾う)。
//! チャネルが開いたら `caps` を 3 通送る。見る側の `{"type":"hello"}` でも送り直す (取りこぼしの取り戻し、0.4.7〜)。
//! 繋がった直後の GOP はチャネルが開いてから流す (`hub`、0.4.10〜)。繋がってからチャネルが開くまでの時間と、
//! 切れたときの理由 (str0m のイベント・最後の受信からの経過) を拡張へ `log` で返す (Refs ippoan/alc-app#838)。

use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::channel::ChannelId;
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use crate::hub::{Frame, Sink};
use crate::native::Out;
use crate::{ptz, stun, talk};

/// 見る人の声の溜め置きの上限 (20ms × 50 = 1 秒)。main が毎巡引き取るので普通は溜まらない
const MAX_MIC: usize = 50;

/// `pointer` の溜め置きの上限 (move 30Hz の 2 秒ぶん)
const MAX_POINTER: usize = 64;

/// answer が来てから繋がるまでの猶予。offer を出してから answer が来るまでも同じだけ待つ
/// (見る側が answer を返す前に居なくなり、cam-room の `peer_left` も来ないと、待ち続けて見る人の数に残るため)
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// 1 巡で 1 人ぶん処理する受信の上限。溜まっている分はまとめて読むが、1 人が巡を独り占めしないよう上限を付ける
/// (0.4.9 までは 1 巡 1 datagram で、見る人が多いと STUN・SCTP の返事が巡の数だけ遅れた)
const MAX_RECV: usize = 32;

pub struct Viewer {
    /// cam-room の DO が付けた viewer_id (host → 拡張のメッセージに付けて返す)
    id: String,
    rtc: Rtc,
    socket: UdpSocket,
    local: SocketAddr,
    /// 映像・音声の mid (offer を作ってから)
    mid: Option<Mid>,
    pt: Option<Pt>,
    audio_mid: Option<Mid>,
    audio_pt: Option<Pt>,
    /// カメラの音を送った量 (8kHz のサンプル数 = RTP の時刻)
    audio_ts: u64,
    /// 見る人の声 (PCMU のペイロード)。main が `take_mic` で引き取る
    mic: Vec<Vec<u8>>,
    pending: Option<SdpPendingOffer>,
    /// STUN の答え待ち (別スレッド)。答えが来たら offer を作って `Out::SdpOffer` で出す。待っている間は UDP に触らない
    gathering: Option<Receiver<Option<SocketAddr>>>,
    offered_at: Instant,
    answered_at: Option<Instant>,
    connected: bool,
    /// ICE/DTLS が繋がった時刻 (チャネルが開くまでの時間と、切れたときの診断に使う)
    connected_at: Option<Instant>,
    /// 最後に UDP を受けた時刻と、そのうち STUN (見る側の consent・keepalive) の時刻 (切れたときの診断)
    last_recv: Option<Instant>,
    last_stun: Option<Instant>,
    /// 受けた datagram の数 (テストと診断)
    received: u64,
    /// 受信を待たずに読む (2 つ目以降の datagram) 状態にしてある
    nonblocking: bool,
    /// データチャネル `ptz` (開いてから)
    ptz: Option<ChannelId>,
    /// チャネルが開いたら送る自己更新の `caps` (`remote::caps`)
    update_caps: String,
    /// 見る側から届いた `ptz` の文字列 (main が `take_ptz` で引き取る)
    inbox: Vec<String>,
    /// データチャネル `pointer` (開いてから)
    pointer: Option<ChannelId>,
    /// 見る側から届いた `pointer` の文字列 (main が `take_pointer` で引き取る)
    pointer_inbox: Vec<String>,
    buf: Vec<u8>,
}

impl Viewer {
    /// 見る人を作る。STUN は待たない: 答え (か失敗) を別スレッドから受けた後の [`Viewer::step`] が offer を作り、
    /// `Out::SdpOffer` と `Out::Peer` (answer 待ち) を出す。`rtsp_url` は LAN 側の IP を決めるためだけに使う
    pub fn new(id: &str, rtsp_url: &str, stun_server: &str, update_caps: String) -> Result<Self, String> {
        let stun_addr = resolve(stun_server.trim_start_matches("stun:"));
        let lan_ip = route_ip(rtsp_url, stun_addr).ok_or("LAN のアドレスが分かりません")?;
        let socket = UdpSocket::bind((lan_ip, 0)).map_err(|e| format!("UDP を開けません ({})", e.kind()))?;
        let local = socket.local_addr().map_err(|e| e.to_string())?;

        let mut rtc = RtcConfig::new().clear_codecs().enable_h264(true).enable_pcmu(true, false).build(Instant::now());
        let host = Candidate::host(local, "udp").map_err(|e| format!("host 候補: {e}"))?;
        rtc.add_local_candidate(host);

        // 同じ UDP の写しで引く (別の UDP では NAT の対応の port が違い、srflx 候補として使えない)。
        // 写しが作れない・STUN サーバーが引けないときは host 候補だけ (今までの「STUN が取れない」と同じ)
        let (tx, rx) = mpsc::channel();
        match (stun_addr, socket.try_clone()) {
            (Some(server), Ok(s)) => {
                thread::spawn(move || {
                    let _ = tx.send(stun::query(&s, server, txid()));
                });
            }
            _ => {
                let _ = tx.send(None);
            }
        }

        Ok(Self {
            id: id.to_string(),
            rtc,
            socket,
            local,
            mid: None,
            pt: None,
            audio_mid: None,
            audio_pt: None,
            audio_ts: 0,
            mic: Vec::new(),
            pending: None,
            gathering: Some(rx),
            offered_at: Instant::now(),
            answered_at: None,
            connected: false,
            connected_at: None,
            last_recv: None,
            last_stun: None,
            received: 0,
            nonblocking: false,
            ptz: None,
            update_caps,
            inbox: Vec::new(),
            pointer: None,
            pointer_inbox: Vec::new(),
            buf: vec![0u8; 2000],
        })
    }

    /// STUN の答えを待っている (offer をまだ出していない)
    #[cfg(test)]
    fn is_gathering(&self) -> bool {
        self.gathering.is_some()
    }

    /// STUN の答えが来ていれば srflx 候補を足して offer を作る。まだなら `Ok(false)`
    fn poll_gathering(&mut self, out: &mut dyn FnMut(Out)) -> Result<bool, String> {
        let Some(rx) = &self.gathering else { return Ok(true) };
        let public = match rx.try_recv() {
            Ok(public) => public,
            Err(TryRecvError::Empty) => return Ok(false),
            // スレッドが答えずに居なくなった: host 候補だけで続ける
            Err(TryRecvError::Disconnected) => None,
        };
        self.gathering = None;
        if let Some(c) = public.and_then(|p| Candidate::server_reflexive(p, self.local, "udp").ok()) {
            self.rtc.add_local_candidate(c);
        }
        // 候補を全部足してから offer を作る (non-trickle)
        let mut api = self.rtc.sdp_api();
        let mid = api.add_media(MediaKind::Video, Direction::SendOnly, Some("alc-cam".into()), Some("camera".into()), None);
        let audio_mid = api.add_media(MediaKind::Audio, Direction::SendRecv, Some("alc-cam".into()), Some("camera-audio".into()), None);
        api.add_channel("ptz".into());
        api.add_channel("pointer".into());
        let (offer, pending) = api.apply().ok_or("offer を作れません")?;
        self.mid = Some(mid);
        self.audio_mid = Some(audio_mid);
        self.pending = Some(pending);
        self.offered_at = Instant::now();
        out(Out::SdpOffer { viewer_id: self.id.clone(), sdp: offer.to_sdp_string() });
        out(Out::Peer { viewer_id: self.id.clone(), ok: false, message: "offer を送信、answer 待ち".into(), closed: false });
        Ok(true)
    }

    pub fn accept_answer(&mut self, sdp: &str) -> Result<(), String> {
        let pending = self.pending.take().ok_or("offer を出していないのに answer が来ました")?;
        let answer = SdpAnswer::from_sdp_string(sdp).map_err(|e| format!("answer が読めません: {e}"))?;
        self.rtc.sdp_api().accept_answer(pending, answer).map_err(|e| format!("answer を受けられません: {e}"))?;
        self.answered_at = Some(Instant::now());
        Ok(())
    }

    /// 見る側からの trickle 候補 (任意)。読めないものは捨てる
    pub fn add_candidate(&mut self, v: &Value) {
        let Some(s) = v.get("candidate").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
        let s = s.trim_start_matches("a=");
        if let Ok(c) = Candidate::from_sdp_string(s) {
            self.rtc.add_remote_candidate(c);
        }
    }

    /// 1 巡ぶん進める (UDP は最大 `max_wait` 待つ)。`Err` は相手が切れた・繋がらなかった (畳む。理由つき)。
    /// 溜まっている受信は [`MAX_RECV`] までまとめて処理する (2 つ目以降は待たない)。
    /// STUN の答え待ちの間は答えを覗くだけで戻る (UDP は STUN のスレッドが読んでいるので触らない)
    pub fn step(&mut self, max_wait: Duration, out: &mut dyn FnMut(Out)) -> Result<(), String> {
        if !self.poll_gathering(out)? {
            return Ok(());
        }
        let mut handled = 0;
        loop {
            let timeout = self.drain(out)?;
            if handled >= MAX_RECV {
                return Ok(());
            }
            let now = Instant::now();
            if timeout <= now {
                // str0m の時計を進める (STUN の再送・keepalive)。受信は次の回で
                self.rtc.handle_input(Input::Timeout(now)).map_err(|e| e.to_string())?;
                handled += 1;
                continue;
            }
            // 1 つ目は最大 max_wait 待つ。2 つ目以降は溜まっている分だけ (待たない)
            let wait = if handled == 0 { (timeout - now).min(max_wait) } else { Duration::ZERO };
            match self.recv(wait)? {
                Some(Got::Data(at, source, n)) => {
                    // 読めない datagram は捨てる (次を読む)
                    if let Ok(contents) = self.buf[..n].try_into() {
                        let input = Input::Receive(at, Receive { proto: Protocol::Udp, source, destination: self.local, contents });
                        self.rtc.handle_input(input).map_err(|e| e.to_string())?;
                    }
                    handled += 1;
                }
                Some(Got::Skip) => handled += 1,
                None if handled == 0 => {
                    self.rtc.handle_input(Input::Timeout(Instant::now())).map_err(|e| e.to_string())?;
                    self.drain(out)?;
                    return Ok(());
                }
                None => {
                    self.drain(out)?;
                    return Ok(());
                }
            }
        }
    }

    /// str0m の出力を出し切る (送信・イベント)。次に時計を進める時刻を返す
    fn drain(&mut self, out: &mut dyn FnMut(Out)) -> Result<Instant, String> {
        let timeout = loop {
            match self.rtc.poll_output().map_err(|e| e.to_string())? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    let _ = self.socket.send_to(&t.contents, t.destination);
                }
                Output::Event(Event::Connected) => {
                    self.connected = true;
                    self.connected_at = Some(Instant::now());
                    out(Out::Peer { viewer_id: self.id.clone(), ok: true, message: "接続 (P2P)".into(), closed: false });
                }
                Output::Event(Event::IceConnectionStateChange(IceConnectionState::Disconnected)) => {
                    return Err(self.lost("ICE が Disconnected (str0m: 見る側と STUN が通らなくなった)"));
                }
                // 繋がった後の ICE の揺れ (選んだ組が落ちて探し直す等) は診断に残す
                Output::Event(Event::IceConnectionStateChange(state)) if self.connected => {
                    let message = format!("見る人 {}: ICE {state:?} ({})", self.id, self.since());
                    out(Out::Log { message });
                }
                // 見る側が PeerConnection を閉じた (DTLS の close_notify・SCTP が切れた)。この後 ICE の Disconnected は来ない
                Output::Event(Event::Closed) => return Err(self.lost("見る側が閉じた (str0m: Closed)")),
                Output::Event(Event::ChannelOpen(id, label)) if label == "ptz" => {
                    self.ptz = Some(id);
                    let caps = self.update_caps.clone();
                    self.send_caps(&caps);
                    let message = match self.connected_at {
                        Some(t) => format!("接続 (P2P)・チャネルまで {} ms", t.elapsed().as_millis()),
                        None => "接続 (P2P)・チャネルが先に開いた".into(),
                    };
                    out(Out::Log { message: format!("見る人 {}: {message}", self.id) });
                    out(Out::Peer { viewer_id: self.id.clone(), ok: true, message, closed: false });
                }
                Output::Event(Event::MediaData(d)) if Some(d.mid) == self.audio_mid && d.params.spec().codec == Codec::PCMU => {
                    if self.mic.len() < MAX_MIC {
                        self.mic.push(d.data.to_vec());
                    }
                }
                Output::Event(Event::ChannelData(d)) if Some(d.id) == self.ptz && !d.binary => {
                    self.inbox.push(String::from_utf8_lossy(&d.data).into_owned());
                }
                Output::Event(Event::ChannelClose(id)) if Some(id) == self.ptz => self.ptz = None,
                Output::Event(Event::ChannelOpen(id, label)) if label == "pointer" => self.pointer = Some(id),
                // move は最大 30Hz で来る。main が毎巡引き取るので普通は溜まらない (溜まったら古いものから捨てる)
                Output::Event(Event::ChannelData(d)) if Some(d.id) == self.pointer && !d.binary => {
                    if self.pointer_inbox.len() >= MAX_POINTER {
                        self.pointer_inbox.remove(0);
                    }
                    self.pointer_inbox.push(String::from_utf8_lossy(&d.data).into_owned());
                }
                Output::Event(Event::ChannelClose(id)) if Some(id) == self.pointer => self.pointer = None,
                Output::Event(_) => {}
            }
        };
        if !self.rtc.is_alive() {
            return Err(self.lost("str0m が止まった (is_alive が false)"));
        }
        if !self.connected && self.answered_at.is_some_and(|t| t.elapsed() > CONNECT_TIMEOUT) {
            return Err(self.lost("見る側と繋がりませんでした (NAT 越えに失敗した可能性)"));
        }
        if self.pending.is_some() && self.offered_at.elapsed() > CONNECT_TIMEOUT {
            return Err("見る側から answer が来ませんでした".into());
        }
        Ok(timeout)
    }

    /// UDP を 1 つ読む (最大 `wait`。0 なら溜まっている分だけ)。何も無ければ `None`
    fn recv(&mut self, wait: Duration) -> Result<Option<Got>, String> {
        let nonblocking = wait.is_zero();
        if nonblocking != self.nonblocking {
            self.socket.set_nonblocking(nonblocking).map_err(|e| e.to_string())?;
            self.nonblocking = nonblocking;
        }
        if !nonblocking {
            self.socket.set_read_timeout(Some(wait)).map_err(|e| e.to_string())?;
        }
        self.buf.resize(2000, 0);
        match self.socket.recv_from(&mut self.buf) {
            Ok((n, source)) => {
                let now = Instant::now();
                self.received += 1;
                self.last_recv = Some(now);
                // RFC 7983: 先頭 0〜3 は STUN
                if self.buf.first().is_some_and(|b| *b < 4) {
                    self.last_stun = Some(now);
                }
                Ok(Some(Got::Data(now, source, n)))
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Ok(None),
            // Windows は相手の port が閉じていると ConnectionReset を返す。致命ではない (次を読む)
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => Ok(Some(Got::Skip)),
            Err(e) => Err(format!("UDP の受信に失敗 ({})", e.kind())),
        }
    }

    /// 切れた・畳む理由に、繋がってからの時間と最後の受信からの経過を足す (拡張の `peer` の `message` に入る)
    fn lost(&self, what: &str) -> String {
        format!("{what} ({})", self.since())
    }

    fn since(&self) -> String {
        let ago = |t: Option<Instant>| t.map_or("なし".to_string(), |t| format!("{:.1} 秒前", t.elapsed().as_secs_f32()));
        let up = self.connected_at.map_or("未接続".to_string(), |t| format!("接続から {} 秒", t.elapsed().as_secs()));
        format!("{up}・最後の受信 {}・最後の STUN {}・受信 {} 個", ago(self.last_recv), ago(self.last_stun), self.received)
    }

    pub fn take_mic(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.mic)
    }

    pub fn take_ptz(&mut self) -> Vec<String> {
        std::mem::take(&mut self.inbox)
    }

    pub fn take_pointer(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pointer_inbox)
    }

    /// `caps` 3 通 (首振り・通話・自己更新) を送る。チャネルが開いた時と `hello` を受けた時
    pub fn send_caps(&mut self, update_caps: &str) {
        for text in caps(update_caps) {
            self.send_ptz(&text);
        }
    }

    /// データチャネル `ptz` へ 1 通 (開いていなければ捨てる)
    pub fn send_ptz(&mut self, text: &str) {
        if let Some(mut ch) = self.ptz.and_then(|id| self.rtc.channel(id)) {
            let _ = ch.write(false, text.as_bytes());
        }
    }
}

/// UDP を 1 つ読んだ結果 (`Viewer::recv`)
enum Got {
    /// `buf[..n]` に入った (受けた時刻・送り元)
    Data(Instant, SocketAddr, usize),
    /// 読めたが中身は無い (Windows の ConnectionReset)
    Skip,
}

impl Sink for Viewer {
    fn is_connected(&self) -> bool {
        self.connected
    }

    fn channel_open(&self) -> bool {
        self.ptz.is_some()
    }

    fn write(&mut self, f: &Frame) -> Result<(), String> {
        let Some(writer) = self.mid.and_then(|mid| self.rtc.writer(mid)) else { return Ok(()) };
        let pt = match self.pt {
            Some(pt) => pt,
            None => {
                let Some(pt) = writer.payload_params().find(|p| p.spec().codec == Codec::H264).map(|p| p.pt()) else {
                    return Err("見る側が H.264 を受けません".into());
                };
                self.pt = Some(pt);
                pt
            }
        };
        writer.write(pt, Instant::now(), MediaTime::from_90khz(f.ts), f.data.clone()).map_err(|e| e.to_string())
    }

    fn write_audio(&mut self, pcmu: &[u8]) -> Result<(), String> {
        let Some(writer) = self.audio_mid.and_then(|mid| self.rtc.writer(mid)) else { return Ok(()) };
        let pt = match self.audio_pt {
            Some(pt) => pt,
            None => {
                let Some(pt) = writer.payload_params().find(|p| p.spec().codec == Codec::PCMU).map(|p| p.pt()) else {
                    return Err("見る側が PCMU を受けません".into());
                };
                self.audio_pt = Some(pt);
                pt
            }
        };
        let ts = self.audio_ts;
        self.audio_ts += pcmu.len() as u64;
        writer.write(pt, Instant::now(), MediaTime::new(ts, Frequency::EIGHT_KHZ), pcmu.to_vec()).map_err(|e| e.to_string())
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.rtc.disconnect();
    }
}

/// チャネルが開いた時と `hello` を受けた時に送る `caps` (首振り → 通話 → 自己更新の順)
fn caps(update_caps: &str) -> [String; 3] {
    [ptz::caps(), talk::caps(), update_caps.to_string()]
}

/// 見る側からの `{"type":"hello"}` なら true (caps の送り直しの頼み。他の欄は見ない)
pub fn is_hello(text: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(text) else { return false };
    v.get("type").and_then(Value::as_str) == Some("hello")
}

fn resolve(hostport: &str) -> Option<SocketAddr> {
    hostport.to_socket_addrs().ok()?.find(SocketAddr::is_ipv4)
}

/// カメラ (LAN) へ向かうときに使うこちらの IP。UDP を connect するだけで経路表を引ける (パケットは出ない)。
/// カメラの名前が引けなければ STUN サーバーへの経路で代える
fn route_ip(rtsp_url: &str, stun_addr: Option<SocketAddr>) -> Option<IpAddr> {
    let camera = cam_rtsp::target(rtsp_url).ok().and_then(|(h, p)| resolve(&format!("{h}:{p}")));
    for dest in [camera, stun_addr].into_iter().flatten() {
        let s = UdpSocket::bind("0.0.0.0:0").ok()?;
        if s.connect(dest).is_ok() {
            if let Ok(a) = s.local_addr() {
                if !a.ip().is_unspecified() {
                    return Some(a.ip());
                }
            }
        }
    }
    None
}

fn txid() -> [u8; 12] {
    let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut id = [0u8; 12];
    id.copy_from_slice(&n.to_le_bytes()[..12]);
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hello_only() {
        assert!(is_hello(r#"{"type":"hello"}"#));
        assert!(is_hello(r#"{"type":"hello","v":1}"#));
        assert!(!is_hello(r#"{"type":"ptz","action":"hello"}"#));
        assert!(!is_hello(r#"{"type":"update","action":"check"}"#));
        assert!(!is_hello("hello"));
        // hello は首振り・通話・自己更新のどれとしても読まれない (main がそれぞれに渡しても何も起きない)
        assert_eq!(ptz::parse(r#"{"type":"hello"}"#), None);
        assert_eq!(talk::parse(r#"{"type":"hello"}"#), None);
        assert_eq!(crate::remote::parse_check(r#"{"type":"hello"}"#), None);
    }

    fn crypto() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| str0m::crypto::from_feature_flags().install_process_default());
    }

    /// offer が出るまで step を回す (STUN の答え待ちの間の step は待たずに戻ること も見る)
    fn offer_of(v: &mut Viewer) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut sdp = None;
        while sdp.is_none() {
            assert!(Instant::now() < deadline, "offer が出ません");
            let gathering = v.is_gathering();
            let t = Instant::now();
            v.step(Duration::from_millis(5), &mut |m| if let Out::SdpOffer { sdp: s, .. } = m { sdp = Some(s) }).unwrap();
            if gathering {
                assert!(t.elapsed() < Duration::from_millis(50), "答え待ちの step が止まった: {:?}", t.elapsed());
            }
            thread::sleep(Duration::from_millis(10));
        }
        sdp.unwrap()
    }

    fn candidates(sdp: &str) -> Vec<&str> {
        sdp.lines().filter(|l| l.starts_with("a=candidate:")).collect()
    }

    #[test]
    fn new_does_not_wait_for_a_silent_stun_server() {
        crypto();
        // 答えない STUN サーバー (今の作りなら new が 1.5 秒止まる)
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let server = silent.local_addr().unwrap().to_string();
        let t = Instant::now();
        let mut v = Viewer::new("v1", "rtsp://127.0.0.1:554/stream2", &server, String::new()).unwrap();
        assert!(t.elapsed() < Duration::from_millis(200), "new が止まった: {:?}", t.elapsed());
        assert!(v.is_gathering());
        // answer は offer の前には受けない
        assert!(v.accept_answer("v=0").is_err());

        let sdp = offer_of(&mut v);
        assert!(!v.is_gathering());
        // STUN が取れなくても host 候補だけで offer を出す
        let c = candidates(&sdp);
        assert_eq!(c.len(), 1, "{sdp}");
        assert!(c[0].contains("typ host"), "{sdp}");
        assert!(sdp.contains("m=video") && sdp.contains("m=audio") && sdp.contains("m=application"), "{sdp}");
        // データチャネル (ptz と pointer) は SCTP の m=application 1 本に載る (ラベルは開くときに DCEP で送る)
        assert_eq!(sdp.matches("m=application").count(), 1, "{sdp}");
    }

    #[test]
    fn srflx_is_asked_from_the_viewers_own_port() {
        crypto();
        // 見えた送り元の port をそのまま 203.0.113.5 に付けて返す偽の STUN サーバー
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap().to_string();
        thread::spawn(move || {
            let mut b = [0u8; 512];
            let Ok((n, from)) = server.recv_from(&mut b) else { return };
            assert!(n >= 20);
            let port = from.port() ^ 0x2112;
            let ip = u32::from(std::net::Ipv4Addr::new(203, 0, 113, 5)) ^ 0x2112_A442;
            let mut r = vec![0x01, 0x01, 0, 12, 0x21, 0x12, 0xa4, 0x42];
            r.extend_from_slice(&b[8..20]);
            r.extend_from_slice(&[0x00, 0x20, 0, 8, 0, 1]);
            r.extend_from_slice(&port.to_be_bytes());
            r.extend_from_slice(&ip.to_be_bytes());
            let _ = server.send_to(&r, from);
        });
        let mut v = Viewer::new("v1", "rtsp://127.0.0.1:554/stream2", &addr, String::new()).unwrap();
        let local = v.local.port();
        let sdp = offer_of(&mut v);
        let srflx: Vec<&str> = candidates(&sdp).into_iter().filter(|c| c.contains("typ srflx")).collect();
        assert_eq!(srflx.len(), 1, "{sdp}");
        // NAT の対応はローカルの port ごと: 見る人の UDP 自身の port で引いた結果であること
        assert!(srflx[0].contains(&format!("203.0.113.5 {local} typ srflx")), "{sdp}");
    }

    #[test]
    fn step_reads_queued_datagrams_together_up_to_a_limit() {
        crypto();
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let server = silent.local_addr().unwrap().to_string();
        let mut v = Viewer::new("v1", "rtsp://127.0.0.1:554/stream2", &server, String::new()).unwrap();
        offer_of(&mut v);
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dest = v.local;
        let send = |n: usize| {
            for _ in 0..n {
                // どの種類 (RFC 7983) にも当たらない datagram。数えて捨てる
                peer.send_to(&[0xff; 8], dest).unwrap();
            }
            thread::sleep(Duration::from_millis(50));
        };
        // 溜まっている分は 1 巡でまとめて読む (0.4.9 までは 1 巡 1 個)
        send(10);
        let before = v.received;
        v.step(Duration::from_millis(5), &mut |_| {}).unwrap();
        assert_eq!(v.received - before, 10);
        // 1 人が巡を独り占めしないよう上限まで。残りは次の巡
        send(MAX_RECV + 5);
        let before = v.received;
        v.step(Duration::from_millis(5), &mut |_| {}).unwrap();
        let first = v.received - before;
        assert!(first <= MAX_RECV as u64 && first >= MAX_RECV as u64 - 2, "{first}");
        v.step(Duration::from_millis(5), &mut |_| {}).unwrap();
        assert_eq!(v.received - before, MAX_RECV as u64 + 5);
        assert!(v.last_stun.is_none() && v.last_recv.is_some());
        assert!(v.since().contains("最後の STUN なし"), "{}", v.since());
    }

    #[test]
    fn caps_are_ptz_talk_update() {
        let update = crate::remote::caps("0.4.7", Some("0.4.7"));
        let sent: Vec<Value> = caps(&update).iter().map(|t| serde_json::from_str(t).unwrap()).collect();
        let kinds: Vec<(&str, &str)> = sent.iter().map(|v| (v["type"].as_str().unwrap(), v["event"].as_str().unwrap())).collect();
        assert_eq!(kinds, [("ptz", "caps"), ("talk", "caps"), ("update", "caps")]);
        assert_eq!(sent[2]["host"], "0.4.7");
    }
}
