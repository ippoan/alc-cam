//! カメラの RTSP を受け続けるスレッド。配信中の host に 1 本、見る人が居なくても張りっぱなしにする
//! (止める旗が立つまで。切れたら 1 秒〜60 秒の指数バックオフで張り直す)。複数の見る人への複製は `hub` の仕事。
//!
//! 張る前に同じカメラの印 (`lock`) を取る: 前の host がまだ TEARDOWN している間は待つ (RTSP を 2 本にしない)。

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cam_rtsp::{AudioTrack, Client, Event};

use crate::lock;

pub enum Cam {
    Frame { key: bool, timestamp_us: f64, data: Vec<u8> },
    /// 音声のトラックがある (繋ぐたびに 1 度)
    AudioTrack(AudioTrack),
    /// 音声のまとまり 1 つ (AAC の AU / G.711)
    Audio(Vec<u8>),
    Status { ok: bool, message: String },
}

/// 受信スレッド 1 本の持ち手。落とすと旗が立ち、スレッドはカメラへ TEARDOWN を送って終わる
/// (終わりを待つなら [`Camera::close`])
pub struct Camera {
    stop: Arc<AtomicBool>,
    pub rx: Receiver<Cam>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Camera {
    pub fn open(rtsp_url: &str) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let thread = Some(spawn(rtsp_url.to_string(), stop.clone(), tx));
        Self { stop, rx, thread }
    }

    /// 止めて、カメラへ TEARDOWN を書き終える (= 印を外す) まで待つ。host が終わる前に呼ぶ
    /// (main から戻るとスレッドも消え、TEARDOWN が届かない)
    pub fn close(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 張り直しの待ちの最初と最後 (カメラの再起動・LAN の瞬断)
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// これだけ流れていたなら一時的な切断として待ちを最初に戻す
const RETRY_RESET_AFTER: Duration = Duration::from_secs(60);
/// 印 (前の host の終わり) を見直す間隔
const LOCK_POLL: Duration = Duration::from_millis(200);
/// 止める旗を見る間隔 (= 読みの待ち)。止めるとき (host の終わり) に TEARDOWN を早く書くため短く
const READ_POLL: Duration = Duration::from_millis(250);
/// これだけ何も読めなければ切れたものとみなす
const READ_STALL: Duration = Duration::from_secs(10);

fn spawn(rtsp_url: String, stop: Arc<AtomicBool>, tx: Sender<Cam>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        // スレッドが終わるまで持つ (TEARDOWN を書いた後に外れる)
        let Some(_lock) = wait_lock(&rtsp_url, &stop, &tx) else { return };
        let mut wait = RETRY_MIN;
        while !stop.load(Ordering::Relaxed) {
            let started = Instant::now();
            let reason = match run(&rtsp_url, &stop, &tx) {
                Ok(()) => return,
                Err(e) => e,
            };
            if started.elapsed() > RETRY_RESET_AFTER {
                wait = RETRY_MIN;
            }
            let msg = format!("{reason} — {}s 後に再接続", wait.as_secs());
            if tx.send(Cam::Status { ok: false, message: msg }).is_err() {
                return;
            }
            sleep_unless_stopped(wait, &stop);
            wait = next_wait(wait);
        }
    })
}

/// 指数バックオフの次の待ち (1 → 2 → 4 … → 60 秒)
fn next_wait(wait: Duration) -> Duration {
    (wait * 2).min(RETRY_MAX)
}

fn sleep_unless_stopped(d: Duration, stop: &AtomicBool) {
    let until = Instant::now() + d;
    while Instant::now() < until && !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(50));
    }
}

/// 同じカメラの印が取れるまで待つ。止められたら None。印のファイル自体が扱えなければ印なしで進む
fn wait_lock(rtsp_url: &str, stop: &AtomicBool, tx: &Sender<Cam>) -> Option<Option<lock::CameraLock>> {
    let mut told = false;
    loop {
        match lock::try_acquire(rtsp_url) {
            Ok(Some(l)) => return Some(Some(l)),
            Err(e) => {
                let _ = tx.send(Cam::Status { ok: false, message: format!("{e}。印なしで繋ぎます") });
                return Some(None);
            }
            Ok(None) if !told => {
                told = true;
                let _ = tx.send(Cam::Status { ok: false, message: "前の host が RTSP を閉じるのを待っています".into() });
            }
            Ok(None) => {}
        }
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        thread::sleep(LOCK_POLL);
    }
}

/// 止める旗で終わったら Ok、受信が続けられなければ Err (文言に資格情報・宛先は入れない)
fn run(rtsp_url: &str, stop: &AtomicBool, tx: &Sender<Cam>) -> Result<(), String> {
    let (host, port) = cam_rtsp::target(rtsp_url).map_err(|e| e.to_string())?;
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .ok_or("カメラの名前を引けません")?;
    let mut sock = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| format!("カメラに繋がりません ({})", e.kind()))?;
    sock.set_read_timeout(Some(READ_POLL)).map_err(|e| e.to_string())?;
    let _ = sock.set_nodelay(true);

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut client = Client::new(rtsp_url, &format!("{nonce:x}")).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut last_read = Instant::now();
    let mut last_keepalive = Instant::now();
    let mut playing_reported = false;

    loop {
        let out = client.take_output();
        if !out.is_empty() {
            sock.write_all(&out).map_err(|e| format!("カメラへの送信に失敗 ({})", e.kind()))?;
        }
        if stop.load(Ordering::Relaxed) {
            teardown(&mut client, &mut sock);
            return Ok(());
        }

        let n = match sock.read(&mut buf) {
            Ok(0) => return Err("カメラが接続を閉じました".into()),
            Ok(n) => n,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                if last_read.elapsed() > READ_STALL {
                    return Err("カメラから映像が来ません".into());
                }
                continue;
            }
            Err(e) => return Err(format!("カメラからの受信に失敗 ({})", e.kind())),
        };
        last_read = Instant::now();

        for ev in client.feed(&buf[..n]).map_err(|e| e.to_string())? {
            let msg = match ev {
                Event::Codec(codec) => {
                    playing_reported = true;
                    Cam::Status { ok: true, message: format!("受信中 ({codec})") }
                }
                Event::Frame { key, timestamp_us, data } => Cam::Frame { key, timestamp_us, data },
                Event::AudioTrack(t) => Cam::AudioTrack(t),
                Event::Audio { data } => Cam::Audio(data),
            };
            if tx.send(msg).is_err() {
                // 受け手が居ない = 畳まれた
                teardown(&mut client, &mut sock);
                return Ok(());
            }
        }
        if client.is_playing() && !playing_reported {
            playing_reported = true;
            let _ = tx.send(Cam::Status { ok: true, message: "受信開始 (キーフレーム待ち)".into() });
        }
        if client.is_playing() && last_keepalive.elapsed().as_secs() >= u64::from(client.session_timeout_secs() / 2).max(5) {
            client.keepalive();
            last_keepalive = Instant::now();
        }
    }
}

/// カメラ側のセッションを閉じる (送れなくても構わない。閉じないとカメラの同時接続枠を食い続ける機種がある)
fn teardown(client: &mut Client, sock: &mut TcpStream) {
    client.teardown();
    let _ = sock.write_all(&client.take_output());
    let _ = sock.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_from_one_to_sixty_seconds() {
        let mut w = RETRY_MIN;
        let mut seen = vec![w.as_secs()];
        for _ in 0..8 {
            w = next_wait(w);
            seen.push(w.as_secs());
        }
        assert_eq!(seen, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
    }

    #[test]
    fn close_waits_for_thread_and_releases_lock() {
        // 誰も居ない宛先: 繋がらず再接続待ちに入る。close で止まり、印も外れる
        let url = "rtsp://127.0.0.1:59997/close-test";
        let cam = Camera::open(url);
        let first = cam.rx.recv_timeout(Duration::from_secs(10)).expect("状態が届く");
        assert!(matches!(first, Cam::Status { ok: false, .. }));
        let t = Instant::now();
        cam.close();
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(lock::try_acquire(url).unwrap().is_some());
    }

    #[test]
    fn second_camera_waits_for_the_first() {
        let url = "rtsp://127.0.0.1:59998/wait-test";
        let held = lock::try_acquire(url).unwrap().unwrap();
        let cam = Camera::open(url);
        match cam.rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Cam::Status { ok: false, message } => assert!(message.contains("前の host"), "{message}"),
            _ => panic!("待ちの知らせが先"),
        }
        drop(held);
        // 印が外れたら繋ぎに行く (宛先は誰も居ないので再接続待ちが届く)
        match cam.rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            Cam::Status { ok: false, message } => assert!(message.contains("再接続"), "{message}"),
            _ => panic!(),
        }
        cam.close();
    }
}
