//! alc-cam-host: 拠点の Chrome 拡張 (extension/) が native messaging で起動する。
//! 担当カメラがあって配信中 (待機中でない) の間、見る人が居なくても拡張が起動したままにする。
//! stdin が閉じたら (= 拡張が port を切った: 停止・担当カメラの変更・待機への移行・Chrome の終了) カメラへ
//! TEARDOWN を書いてから終わる。
//!
//!   拡張 ──stdin──▶ config / start / stop / sdp_answer / ice_candidate   (config 以外は viewer_id 付き)
//!                   update_check   (自己更新。見る人が居ない時は拡張がこれだけのために起動する)
//!                   pointer        (画面共有の見る側のポインタ。カメラの host が居なければ拡張がこれだけのために起動する)
//!                   idis_list / idis_list_day / idis_fetch / idis_cancel   (IDIS の NVR の録画。`idis`。拡張がこれだけのために起動する)
//!                   legacy_alc_read / legacy_alc_pick   (旧アルコール検知機のファイルを読む・フォルダを選ぶ窓を出す。`legacy_alc`・
//!                   `legacy_pick`。拡張がこれだけのために起動する)
//!                   print_pdf   (PDF をプリンターへ IPP か LPR で送る。`print`。拡張がこれだけのために起動する)
//!                   printer_info   (プリンターの機種名と扱える形式を IPP で聞く。`print`。拡張がこれだけのために起動する)
//!                   flash_device   (USB の端末のファームを書き直す。`flash`。拡張がこれだけのために起動する)
//!                   flash_check / diag_device   (つながっている USB の端末を見る。`flash`・状態を聞く。`diag`)
//!                   beacon / phone_tenko_status   (携帯で点呼のビーコン。`phone_tenko`。点呼の画面がつながっている間、拡張がこのためだけに起動する)
//!                   windows_log_read   (Windows の System ログの USB・電源などの行。`win_log`。拡張がこのためだけに起動する)
//!                   usb_ports   (つながっている COM ポートと USB の機械。`usb_ports`。拡張がこのためだけに起動する)
//!   拡張 ◀─stdout── ready / sdp_offer / camera / peer / log / update / restart
//!                   idis_days / idis_hours / idis_progress / idis_done / idis_error / legacy_alc_files / legacy_alc_picked /
//!                   legacy_alc_error / print_done / print_error / printer_info / diag_done / flash_devices / flash_progress / flash_done / flash_error / heard / state / phone_tenko_status /
//!                   windows_log / windows_log_error / usb_ports / usb_ports_error
//!
//! 首振りは映像と同じ PeerConnection のデータチャネル `ptz` で見る側から直接届き、カメラの管理画面 (HTTP) へ送る
//! (`ptz`。拡張は関わらない)。
//!
//! 音声も同じ PeerConnection (PCMU): カメラのマイク (RTSP の音声) は `cam_audio::Downlink` で PCMU にして全員へ。
//! 見る側の「押して話す」は同じデータチャネルの `talk` で届き (`cam_audio::Floor` が 1 人に絞る)、
//! その人の声を `talk::Talk` がカメラのスピーカー (`audio/transmit.cgi`) へ送る。
//!
//! 拠点 PC の画面共有を見ている管理者のマウスは、拡張から stdin の `pointer` で届き、この PC の本物のカーソルを動かして
//! 左クリックする (`pointer`、0.5.3〜。動かすのは Windows だけ・PC の中で 1 つの host だけ)。カメラが無い PC では
//! 拡張がこのためだけに host を起動する。
//!
//! 見る側は同じデータチャネルの `{"type":"hello"}` で `caps` (首振り・通話・自己更新) の送り直しを頼める (0.4.7〜)。
//!
//! 自己更新は拡張の update_check のほか、見る側からも同じデータチャネルの `update` で頼める (`remote`)。
//! 経過・結果は拡張と見る人全員へ返す。
//!
//! カメラの RTSP は config を受けたらすぐ張り、見る人が 0 人になっても張ったままにする (カメラにつき 1 本。
//! 切れたら 1〜60 秒のバックオフで張り直す)。`hub` は直近の GOP を持ち続け、見る人が来るたび (start) その人への
//! WebRTC の offer を返し、繋がった瞬間に GOP (先頭は SPS/PPS 付きの IDR) から流す。見る人が離れたら
//! その人の PeerConnection だけ畳む。
//!
//! 自己更新で exe を入れ替えたら、見る人が居ないときに `restart` を送って (TEARDOWN して) 終わる。
//! 拡張はすぐ起動し直し、新しい exe で動く。見る人が居て拡張を後回しにしたら、見る人が 0 人になった巡で
//! 確認し直して入れる (0.4.9〜)。見る側の `force` は見る人を待たずに両方入れ替える (`update::Plan`)。

mod camera;
mod hub;
// IDIS の NVR の録画は Windows 7 向けの 32 ビット host には入れない (`idis_off` は「使えません」を返すだけ)
#[cfg(not(target_vendor = "win7"))]
mod idis;
#[cfg(target_vendor = "win7")]
#[path = "idis_off.rs"]
mod idis;
// 見る側からこのカメラ (IDIS の NVR のチャンネル) の録画を再生する (0.5.11〜。Windows 7 向けには無し)
#[cfg(not(target_vendor = "win7"))]
mod rec;
#[cfg(target_vendor = "win7")]
#[path = "rec_off.rs"]
mod rec;
// TS-NS320W 系の SD 録画 (`rec::Backend`、0.5.13〜)
#[cfg(not(target_vendor = "win7"))]
mod rec_sd;
// 録画の再生のテストが使う偽の NVR (cam-idis のテストと同じもの)
#[cfg(all(test, not(target_vendor = "win7")))]
#[path = "../../crates/cam-idis/tests/fake/mod.rs"]
mod fake_nvr;
mod diag;
mod flash;
// 旧アルコール検知機のファイル (0.5.18〜)。使うのは Windows 7 の PC なので、どの向けにも入れる
mod legacy_alc;
mod legacy_pick;
mod lock;
mod native;
mod peer;
mod phone_tenko;
mod pointer;
mod print;
mod ptz;
mod remote;
mod stun;
mod talk;
mod update;
// つながっている機械の一覧 (0.5.34〜)。使うのは Windows 7 の PC なので、どの向けにも入れる
mod usb_ports;
// Windows のログ (0.5.33〜)。使うのは Windows 7 の PC なので、どの向けにも入れる
mod win_log;

use std::cell::Cell;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use camera::{Cam, Camera};
use hub::{Frame, Hub, MAX_VIEWERS};
use native::{In, Out};
use peer::Viewer;
use ptz::Ptz;
use talk::{Talk, TalkEvent};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 1 巡で UDP を待つ時間の合計 (見る人で割る)。stdin とカメラのフレームにもすぐ応じるため短く
const MAX_WAIT: Duration = Duration::from_millis(5);
/// 見る人が居ないときに stdin を待つ時間。RTSP を張っている間はフレームを溜めない (GOP を新しく保つ) よう短く
const IDLE_WAIT_RTSP: Duration = Duration::from_millis(20);
const IDLE_WAIT: Duration = Duration::from_millis(500);
/// 別スレッド (録画の取り出し・フォルダを選ぶ窓) の答えを待っているとき
const IDLE_WAIT_BUSY: Duration = Duration::from_millis(100);

fn main() {
    // `alc-cam-host idis-setup …` 等 (人が打つ。Chrome からの起動の引数は拡張の origin)
    if let Some(code) = idis::cli(&std::env::args().collect::<Vec<_>>()) {
        std::process::exit(code);
    }
    str0m::crypto::from_feature_flags().install_process_default();
    pointer::init();

    let (tx, rx) = mpsc::channel::<Option<Result<In, String>>>();
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        loop {
            match native::read(&mut stdin) {
                Ok(Some(m)) => {
                    if tx.send(Some(m)).is_err() {
                        return;
                    }
                }
                // 閉じた・壊れた: どちらも終わる
                Ok(None) | Err(_) => {
                    let _ = tx.send(None);
                    return;
                }
            }
        }
    });

    let mut stdout = io::stdout().lock();
    // 拡張が居ない (stdout が閉じた)。下の巡で TEARDOWN してから終わる
    let gone = Cell::new(false);
    let mut out = |m: Out| {
        if native::write(&mut stdout, &m).is_err() {
            gone.set(true);
        }
    };
    out(Out::Ready { version: VERSION });

    // 前回の自己更新で脇へ退けた古い exe を消す
    let exe = std::env::current_exe().ok();
    if let Some(exe) = &exe {
        update::cleanup(exe);
    }
    // 見る側へ出す版 (拡張はディスクの manifest.json。自己更新で変わったら読み直す)
    let mut update_caps = remote::caps(VERSION, exe.as_deref().and_then(update::extension_version).as_deref());
    let (upd_tx, upd_rx) = mpsc::channel::<(Out, Option<update::Outcome>)>();
    // 確認は 1 本ずつ・後回しの拡張は見る人 0 人で入れる・入れ替えた exe は見る人 0 人 (force なら今すぐ) で起動し直す
    let mut plan = update::Plan::new(VERSION, exe.as_deref().and_then(update::extension_version).as_deref());
    // 拡張が動いている Chrome の版 (update_check に付いてくる。それまでは分からない)
    let mut chrome: Option<u32> = None;
    // 拡張の入れ替えは見る人が居ない時だけ (再読み込みで配信が切れる)。更新のスレッドが見る
    let watching = Arc::new(AtomicUsize::new(0));

    let mut config: Option<(String, String)> = None;
    let mut hub: Hub<Viewer> = Hub::default();
    let mut camera: Option<Camera> = None;
    let mut ptz: Option<Ptz> = None;
    let mut ptz_ctl = cam_ptz::Controller::default();
    let mut downlink: Option<cam_audio::Downlink> = None;
    let mut floor = cam_audio::Floor::default();
    let mut talk: Option<Talk> = None;
    let mut pointer = pointer::Pointer::default();
    // IDIS の NVR の録画 (最初の idis_* で起動する。1 件ずつ別スレッド)
    let mut idis: Option<idis::Idis> = None;
    // 旧検知機のフォルダを選ぶ窓 (開いている間だけ)
    let mut pick: Option<legacy_pick::Pick> = None;
    // 印刷 (1 件ずつ別スレッド。送り終わるまで数十秒かかることがある)。送っている件数
    let (print_tx, print_rx) = mpsc::channel::<Out>();
    let mut printing = 0usize;
    // 携帯で点呼のビーコン (最初の beacon で起動する)
    let mut phone: Option<phone_tenko::Tenko> = None;
    // このカメラの録画の再生 (NVR のチャンネルのときだけ。config で決まる)
    let mut rec: Option<rec::Rec> = None;

    loop {
        // 話す人の入れ替わり (この巡で起きたもの)。最後に全員へ知らせ、カメラのスピーカーを開け閉めする
        let mut changes: Vec<cam_audio::Change> = Vec::new();
        // 見る人が居ないあいだは stdin を待つ (RTSP を張っていればフレームを捌くため短く)
        let wait = match (hub.is_empty(), camera.is_some()) {
            (false, _) => Duration::ZERO,
            (true, true) => IDLE_WAIT_RTSP,
            // ポインタが出ている間は、間引いた move と 3 秒の非表示を遅らせない
            (true, false) if pointer.is_active() => cam_pointer::MAX_RATE,
            // 録画の取り出し中は途中経過を遅らせない
            (true, false) if phone.is_some() || pick.is_some() || printing > 0 || idis.as_ref().is_some_and(|i| i.is_busy()) => IDLE_WAIT_BUSY,
            (true, false) => IDLE_WAIT,
        };
        let msg = match rx.recv_timeout(wait) {
            Ok(Some(m)) => Some(m),
            // 拡張が port を切った (停止・担当カメラの変更・待機・Chrome の終了・service worker の停止)
            Ok(None) | Err(RecvTimeoutError::Disconnected) => return shutdown(camera),
            Err(RecvTimeoutError::Timeout) => None,
        };
        if gone.get() {
            return shutdown(camera);
        }

        match msg {
            None => {}
            Some(Err(e)) => out(Out::Log { message: format!("読めないメッセージ: {e}") }),
            Some(Ok(In::Config { rtsp_url, stun, name })) => {
                ptz = Ptz::open(&rtsp_url).map_err(|e| out(Out::Log { message: format!("首振りは使えません: {e}") })).ok();
                ptz_ctl = cam_ptz::Controller::default();
                // 宛先が変わった (拡張は普通 host を起動し直すが、念のため): 前のカメラは TEARDOWN してから
                if config.as_ref().is_some_and(|(u, _)| *u != rtsp_url) {
                    if let Some(c) = camera.take() {
                        c.close();
                    }
                    hub.camera_lost();
                    downlink = None;
                }
                rec = rec::Rec::new(&rtsp_url, &name);
                config = Some((rtsp_url, stun));
            }
            Some(Ok(In::Start { viewer_id })) => match &config {
                None => out(Out::Log { message: "config より先に start が来ました".into() }),
                Some(_) if !hub.contains(&viewer_id) && hub.len() >= MAX_VIEWERS => {
                    let message = format!("見る人が上限 ({MAX_VIEWERS}) なので断りました");
                    out(Out::Peer { viewer_id, ok: false, message, closed: true })
                }
                // STUN は待たない: offer は答えが来た後の step が出す (既に見ている人の映像を止めない)
                Some((rtsp_url, stun)) => match Viewer::new(&viewer_id, rtsp_url, stun, update_caps.clone(), rec.as_ref().and_then(rec::Rec::caps)) {
                    Ok(v) => {
                        // 同じ viewer_id の入り直しなら前の分は畳まれる (見る側の前の PeerConnection は consent が切れて failed になる。診断に残す)
                        if hub.contains(&viewer_id) {
                            out(Out::Log { message: format!("見る人 {viewer_id}: 入り直し (前の PeerConnection を畳んで作り直す)") });
                        }
                        let _ = hub.insert(&viewer_id, v);
                        out(Out::Peer { viewer_id, ok: false, message: "STUN で外のアドレスを確認中".into(), closed: false });
                    }
                    Err(message) => out(Out::Peer { viewer_id, ok: false, message, closed: true }),
                },
            },
            Some(Ok(In::Stop { viewer_id })) => {
                ptz_ctl.forget(&viewer_id);
                changes.extend(floor.forget(&viewer_id));
                if hub.remove(&viewer_id).is_some() {
                    out(Out::Peer { viewer_id, ok: false, message: "見る人が離れました".into(), closed: true });
                }
            }
            Some(Ok(In::SdpAnswer { viewer_id, sdp })) => match hub.get_mut(&viewer_id) {
                None => out(Out::Log { message: format!("知らない viewer_id の answer: {viewer_id}") }),
                Some(v) => {
                    if let Err(message) = v.accept_answer(&sdp) {
                        hub.remove(&viewer_id);
                        out(Out::Peer { viewer_id, ok: false, message, closed: true });
                    }
                }
            },
            Some(Ok(In::IceCandidate { viewer_id, candidate })) => match hub.get_mut(&viewer_id) {
                None => out(Out::Log { message: format!("知らない viewer_id の候補: {viewer_id}") }),
                Some(v) => v.add_candidate(&candidate),
            },
            // 確認中に重ねて来たものは捨てる
            Some(Ok(In::UpdateCheck { chrome: c })) => {
                chrome = c.or(chrome);
                if let Some(force) = plan.request(false) {
                    start_update(upd_tx.clone(), watching.clone(), chrome, force);
                }
            }
            // 画面共有の見る側から拡張経由で来たポインタ (config は要らない)
            Some(Ok(In::Pointer { viewer_id, pointer: p })) => {
                pointer.on_message(&viewer_id, &p.to_string(), Instant::now(), &mut |message| {
                    out(Out::Log { message })
                });
            }
            Some(Ok(In::IdisList { id, nvr, names })) => {
                idis.get_or_insert_with(idis::Idis::start).send(idis::Job::List { id }, nvr, names)
            }
            Some(Ok(In::IdisListDay { id, date, nvr, names })) => {
                idis.get_or_insert_with(idis::Idis::start).send(idis::Job::ListDay { id, date }, nvr, names)
            }
            Some(Ok(In::IdisFetch { id, cam, from, to, nvr, names })) => {
                idis.get_or_insert_with(idis::Idis::start).send(idis::Job::Fetch { id, cam, from, to }, nvr, names)
            }
            Some(Ok(In::IdisCancel { id })) => {
                if let Some(i) = &idis {
                    i.cancel(&id);
                }
            }
            Some(Ok(In::LegacyAlcRead { id, dir })) => out(legacy_alc::answer(id, &dir)),
            Some(Ok(In::LegacyAlcPick { id, dir })) => match legacy_pick::Pick::start(id.clone(), dir) {
                Ok(p) => pick = Some(p),
                Err(message) => out(Out::LegacyAlcError { id, message }),
            },
            // 映像を止めないよう別スレッドで送る
            Some(Ok(In::PrintPdf { id, printer, pdf_base64, job_name, sides, fit, protocol })) => {
                printing += 1;
                let tx = print_tx.clone();
                thread::spawn(move || {
                    let _ = tx.send(print::answer(id, &printer, &pdf_base64, &job_name, sides, fit, protocol));
                });
            }
            // 機種名を聞く (0.5.27〜)。答えまで最大 10 秒なので印刷と同じく別スレッド
            Some(Ok(In::PrinterInfo { id, printer })) => {
                printing += 1;
                let tx = print_tx.clone();
                thread::spawn(move || {
                    let _ = tx.send(print::info(id, &printer));
                });
            }
            // 書き直しは 1 分ほどかかるので、印刷と同じく別スレッド
            Some(Ok(In::FlashDevice { id, target, serial })) => {
                printing += 1;
                let tx = print_tx.clone();
                thread::spawn(move || {
                    let progress = tx.clone();
                    let _ = tx.send(flash::answer(id, &target, serial.as_deref(), &move |m| drop(progress.send(m))));
                });
            }
            Some(Ok(In::DiagDevice { id, target, serial })) => {
                printing += 1;
                let tx = print_tx.clone();
                thread::spawn(move || {
                    let _ = tx.send(diag::answer(id, &target, serial.as_deref()));
                });
            }
            // 数秒見るので別スレッド
            Some(Ok(In::FlashCheck { id })) => {
                printing += 1;
                let tx = print_tx.clone();
                thread::spawn(move || {
                    let _ = tx.send(flash::check(id));
                });
            }
            // 最大 10 秒かかるので別スレッド
            Some(Ok(In::WindowsLogRead { id, from_ms, to_ms })) => {
                printing += 1;
                let tx = print_tx.clone();
                thread::spawn(move || {
                    let _ = tx.send(win_log::answer(id, from_ms, to_ms));
                });
            }
            Some(Ok(In::UsbPorts { id })) => {
                printing += 1;
                let tx = print_tx.clone();
                thread::spawn(move || {
                    let _ = tx.send(usb_ports::answer(id));
                });
            }
            Some(Ok(In::Beacon { value, until_ms })) => {
                let now = phone_tenko::Now::current();
                phone.get_or_insert_with(|| phone_tenko::Tenko::new(now)).beacon(&value, until_ms, now).into_iter().for_each(&mut out)
            }
            Some(Ok(In::PhoneTenkoStatus { id })) => out(phone_tenko::status(id)),
        }
        if let Some(p) = &mut phone {
            p.poll(phone_tenko::Now::current()).into_iter().for_each(&mut out);
        }
        while let Ok(m) = print_rx.try_recv() {
            // 途中経過は答えではない
            if !matches!(m, Out::FlashProgress { .. }) {
                printing -= 1;
            }
            out(m);
        }
        if let Some(m) = pick.as_ref().and_then(|p| p.poll(Instant::now())) {
            pick = None;
            out(m);
        }
        if let Some(i) = &idis {
            while let Ok(m) = i.rx.try_recv() {
                out(m);
            }
        }

        while let Ok((m, outcome)) = upd_rx.try_recv() {
            if let Out::Update { state, current, latest, message, .. } = &m {
                if *state != "checking" {
                    plan.finished(outcome.as_ref());
                    update_caps = remote::caps(VERSION, exe.as_deref().and_then(update::extension_version).as_deref());
                }
                let text = remote::state(state, current, latest.as_deref(), message);
                for viewer_id in hub.ids() {
                    if let Some(v) = hub.get_mut(&viewer_id) {
                        v.send_ptz(&text);
                    }
                }
            }
            out(m);
        }

        // カメラ → 全員へ複製
        if let Some(cam) = &camera {
            loop {
                match cam.rx.try_recv() {
                    Ok(Cam::Status { ok, message }) => {
                        if !ok {
                            // 切れた・張り直し待ち: 古い GOP を張り直した後に続けない
                            hub.camera_lost();
                        }
                        out(Out::Camera { ok, message })
                    }
                    Ok(Cam::Frame { key, timestamp_us, data }) => {
                        let f = Frame { key, ts: (timestamp_us * 0.09) as u64, data: data.into() };
                        for (viewer_id, _, message) in hub.on_frame(f) {
                            changes.extend(floor.forget(&viewer_id));
                            out(Out::Peer { viewer_id, ok: false, message, closed: true });
                        }
                    }
                    Ok(Cam::AudioTrack(track)) => {
                        downlink = cam_audio::Downlink::new(&track)
                            .map_err(|e| out(Out::Log { message: format!("カメラの音は流せません: {e}") }))
                            .ok();
                        if downlink.is_some() {
                            out(Out::Log { message: format!("カメラの音: {}", track.describe()) });
                        }
                    }
                    // 聞く人が居なければ AAC を解かない
                    Ok(Cam::Audio(_)) if hub.is_empty() => {}
                    Ok(Cam::Audio(unit)) => {
                        for pcmu in downlink.as_mut().map(|d| d.push(&unit)).unwrap_or_default() {
                            hub.on_audio(&pcmu);
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    // 受信スレッドが居なくなった。下で開き直す
                    Err(TryRecvError::Disconnected) => {
                        camera = None;
                        break;
                    }
                }
            }
        }

        // 見る人ごとの WebRTC。1 人の失敗はその人だけ外す
        if !hub.is_empty() {
            let per = MAX_WAIT / hub.len() as u32;
            for viewer_id in hub.ids() {
                let Some(v) = hub.get_mut(&viewer_id) else { continue };
                let Err(message) = v.step(per, &mut out) else { continue };
                hub.remove(&viewer_id);
                changes.extend(floor.forget(&viewer_id));
                out(Out::Log { message: format!("見る人 {viewer_id}: 畳みました: {message}") });
                out(Out::Peer { viewer_id, ok: false, message, closed: true });
            }
            // GOP はチャネルが開いてから (か繋がって 2 秒後に)、少しずつ流す (`hub`)
            let flushed = hub.flush_connected(Instant::now());
            for s in flushed.started {
                let why = if s.channel_open { "チャネルが開いた" } else { "チャネルが開かないまま 2 秒" };
                let message = format!(
                    "見る人 {}: GOP を流し始め ({why}・接続から {} ms): {} フレーム {} バイト",
                    s.viewer_id,
                    s.waited.as_millis(),
                    s.frames,
                    s.bytes
                );
                out(Out::Log { message });
            }
            for (viewer_id, _, message) in flushed.failed {
                changes.extend(floor.forget(&viewer_id));
                out(Out::Peer { viewer_id, ok: false, message, closed: true });
            }
        }

        // 首振り: 見る側の命令 → 交通整理 → カメラへ 1 本ずつ → 結果を命令した人へ
        let now = Instant::now();
        let mut replies = Vec::new();
        // 見る側からの更新の確認 (Some(force))。1 巡に何通来ても 1 回、どれかが force なら force
        let mut remote_check: Option<bool> = None;
        // 録画の再生への切り替え (見る人, true = 録画 / false = ライブ)
        let mut rec_switch: Vec<(String, bool)> = Vec::new();
        for viewer_id in hub.ids() {
            let Some(v) = hub.get_mut(&viewer_id) else { continue };
            // 話している人の声だけをカメラへ。他の人の声は捨てる
            let mic = v.take_mic();
            if let (Some(t), Some(true)) = (&talk, floor.talker().map(|id| id == viewer_id)) {
                mic.into_iter().for_each(|p| t.send(p));
            }
            for text in v.take_ptz() {
                // 見る側が caps を取りこぼした (チャネルが遅れて開いた等): その人にだけ送り直す
                if peer::is_hello(&text) {
                    v.send_caps(&update_caps);
                    continue;
                }
                if let Some(sw) = rec.as_mut().and_then(|r| r.on_text(&viewer_id, &text)) {
                    rec_switch.extend(sw.map(|on| (viewer_id.clone(), on)));
                    continue;
                }
                if let Some(force) = remote::parse_check(&text) {
                    remote_check = Some(remote_check.unwrap_or(false) || force);
                    continue;
                }
                match talk::parse(&text) {
                    Some(talk::Action::Start) => changes.extend(floor.start(&viewer_id, now)),
                    Some(talk::Action::Stop) => changes.extend(floor.stop(&viewer_id)),
                    None => {}
                }
                match ptz::parse(&text) {
                    None => {}
                    Some((action, Err(message))) => v.send_ptz(&ptz::reply(&action, false, false, &message)),
                    Some((action, Ok(_))) if ptz.is_none() => v.send_ptz(&ptz::reply(&action, false, true, "首振りは使えません")),
                    Some((_, Ok(cmd))) => replies.extend(ptz_ctl.command(&viewer_id, cmd, now)),
                }
            }
        }
        // 録画の再生: 切り替え → NVR のフレームと位置をその人へ。終わったらライブに戻す
        if let Some(r) = rec.as_mut() {
            for (viewer_id, on) in rec_switch {
                if !hub.set_rec(&viewer_id, on, now) && on {
                    r.refuse(&viewer_id);
                }
            }
            r.retain(|id| hub.contains(id));
            for o in r.poll() {
                match o {
                    rec::RecOut::Text { viewer_id, text } => {
                        if let Some(v) = hub.get_mut(&viewer_id) {
                            v.send_ptz(&text);
                        }
                    }
                    rec::RecOut::Frame { viewer_id, frame } => {
                        if let Some((viewer_id, _, message)) = hub.on_rec_frame(&viewer_id, &frame) {
                            changes.extend(floor.forget(&viewer_id));
                            out(Out::Peer { viewer_id, ok: false, message, closed: true });
                        }
                    }
                    rec::RecOut::Live { viewer_id } => {
                        hub.set_rec(&viewer_id, false, now);
                    }
                    // SD の一覧が読めた: 居る人に caps を送り、以後の caps (hello の送り直し) にも入れる
                    rec::RecOut::Caps { text } => {
                        for viewer_id in hub.ids() {
                            if let Some(v) = hub.get_mut(&viewer_id) {
                                v.set_rec_caps(&text);
                                v.send_ptz(&text);
                            }
                        }
                    }
                }
            }
            // 取り出した MP4 を、SCTP に空きがある分だけ流す
            for viewer_id in r.sending() {
                if let Some(v) = hub.get_mut(&viewer_id) {
                    r.pump(&viewer_id, &mut |binary, data| v.try_send_ptz(binary, data));
                }
            }
        }
        // 画面共有のポインタ: 間引いた move を動かし、3 秒 move が無ければ区切る
        pointer.poll(now, &mut |message| out(Out::Log { message }));
        if let Some(p) = &ptz {
            while let Ok((job, result)) = p.rx.try_recv() {
                replies.extend(ptz_ctl.done(&job, result));
            }
            if let Some(job) = ptz_ctl.poll(now) {
                p.send(job);
            }
        }
        for r in replies {
            if let Some(v) = hub.get_mut(&r.to) {
                v.send_ptz(&ptz::reply(r.action, r.ok, r.unsupported, &r.message));
            }
        }

        // 見る側からの更新の確認 (拡張の update_check と同じ。確認中なら重ねない)
        if let Some(force) = remote_check.and_then(|f| plan.request(f)) {
            let how = if force { "見る側から強制の更新を頼まれました (見る人が居ても入れ替えます)" } else { "見る側から更新の確認を頼まれました" };
            out(Out::Log { message: how.into() });
            start_update(upd_tx.clone(), watching.clone(), chrome, force);
        }

        // 通話: カメラ側の結果を話そうとした人へ。繋がらなければその人を外す
        if let Some(t) = &talk {
            if let Ok(ev) = t.rx.try_recv() {
                let talker = floor.talker().map(str::to_string);
                match ev {
                    TalkEvent::Ready(format) => {
                        if let Some(v) = talker.as_deref().and_then(|id| hub.get_mut(id)) {
                            v.send_ptz(&talk::result(true, false, &format!("カメラのスピーカーに接続 ({format})")));
                        }
                    }
                    TalkEvent::Failed { busy, message } => {
                        out(Out::Log { message: format!("通話: {message}") });
                        if let Some(id) = talker {
                            if let Some(v) = hub.get_mut(&id) {
                                v.send_ptz(&talk::result(false, busy, &message));
                            }
                            changes.extend(floor.refuse(&id, Instant::now()));
                        }
                        talk = None;
                    }
                }
            }
        }
        changes.extend(floor.poll(now));
        if !changes.is_empty() {
            let talker = floor.talker().map(str::to_string);
            for viewer_id in hub.ids() {
                if let Some(v) = hub.get_mut(&viewer_id) {
                    v.send_ptz(&talk::state(talker.is_some(), talker.as_deref() == Some(viewer_id.as_str())));
                }
            }
            match (&config, &talker, talk.is_some()) {
                (Some((rtsp_url, _)), Some(_), false) => {
                    talk = Talk::open(rtsp_url).map_err(|e| out(Out::Log { message: format!("通話は使えません: {e}") })).ok();
                }
                (_, None, true) => talk = None, // 切断 = カメラ側の通話も終わる
                _ => {}
            }
        }

        watching.store(hub.len(), Ordering::Relaxed);

        // 後回しにした拡張: 見る人が 0 人になった巡で確認し直して入れる (拡張の 2 分後の確認し直しを待たない)
        if plan.on_idle(hub.len()) {
            out(Out::Log { message: "見る人が居なくなったので、後回しにした拡張の更新を入れます".into() });
            start_update(upd_tx.clone(), watching.clone(), chrome, false);
        }

        // 入れ替えた exe で動き直す: 見る人が居ないときだけ (映像を切らない。force なら待たない)。
        // 確認のためだけの host (config なし) は拡張がすぐ切るので何もしない
        if plan.should_restart(hub.len(), config.is_some()) {
            out(Out::Restart { message: "自己更新した host で起動し直します".into() });
            return shutdown(camera);
        }

        // RTSP は config があれば見る人が居なくても 1 本張っておく (TEARDOWN は host の終わりだけ)
        if let (Some((rtsp_url, _)), None) = (&config, &camera) {
            camera = Some(Camera::open(rtsp_url));
        }
    }
}

/// カメラへ TEARDOWN を書き終えてから終わる (main から戻るとスレッドも消える)
fn shutdown(camera: Option<Camera>) {
    if let Some(c) = camera {
        c.close();
    }
}

fn update_msg(state: &'static str, latest: Option<String>, message: String) -> Out {
    Out::Update { state, current: VERSION, latest, message, extension_deferred: false, extension_on_idle: false, extension_installed: false }
}

/// 自己更新は別スレッドで (落とす間も映像を止めない)。結果は `tx` へ。入れ替えは Windows だけ
/// `tx` には (拡張へ返す update, 終わった確認の結果 (checking と版の情報が読めなかったときは None)) を送る。
/// `force` は見る人が居ても拡張を入れ替える (見ている人の映像は拡張の読み込み直しで一度切れる)
fn start_update(tx: mpsc::Sender<(Out, Option<update::Outcome>)>, watching: Arc<AtomicUsize>, chrome: Option<u32>, force: bool) {
    if !cfg!(windows) {
        let _ = tx.send((update_msg("unsupported", None, "自己更新は Windows だけです".into()), None));
        return;
    }
    let _ = tx.send((update_msg("checking", None, String::new()), None));
    thread::spawn(move || {
        let busy = move || !force && watching.load(Ordering::Relaxed) > 0;
        let res = std::env::current_exe()
            .map_err(|e| format!("自分の場所が分かりません: {e}"))
            .and_then(|exe| update::check(&update::GitHub::default(), VERSION, &exe, chrome, &busy));
        let _ = tx.send(match res {
            Ok(o) => {
                let (state, message) = update::summarize(&o, force);
                let extension_deferred = o.extension == update::Part::Deferred;
                let extension_installed = matches!(o.extension, update::Part::Installed | update::Part::Adjusted);
                let latest = Some(o.latest.clone());
                let m = Out::Update {
                    state,
                    current: VERSION,
                    latest,
                    message,
                    extension_deferred,
                    // 後回しにした拡張は、見る人が 0 人になった巡でこの host が入れる (`update::Plan`)
                    extension_on_idle: extension_deferred,
                    extension_installed,
                };
                (m, Some(o))
            }
            Err(e) => (update_msg("failed", None, e), None),
        });
    });
}
