// 拠点側の中継の本体 (MV3 の service worker)。パネルを開いていなくても、Chrome が動いている間ずっと配信する。
//
//   カメラ ─RTSP─▶ alc-cam-host (Rust, native messaging) ─WebRTC (P2P)─▶ 見る側 (alc-app の TenkoCameraView)
//                          ▲ stdin/stdout                                  ▲
//                          └── この worker ─WebSocket─ /cam-room/<拠点ID> ──┘ (SDP だけ)
//
// 拠点側 (device) の振る舞いは alc-gw の docs/camera-relay-convention.md のとおり:
// 見る側が入ってきたら (peer_joined) host が offer を作り (non-trickle)、出ていったら (peer_left) その人の PeerConnection を畳む。
// 映り始めを速くするため、host (とカメラの RTSP) は見る人が居なくても配信中 (cam-room に入れて待機中でない) なら
// 起動したままにする。host を止める (= TEARDOWN) のは「停止」・担当カメラの変更・待機への移行・Chrome の終了だけ
// (cam-room の WebSocket の瞬断では止めない)。service worker が止まると port が切れて host も TEARDOWN して終わり、
// 起き直した worker が起動し直す (前の host が終わるまで次の host は RTSP を張らない。host/src/lock.rs)。
// cam-room には proto=2 で入り、見る人を複数 (DO が付ける viewer_id で区別) 同時に持つ。
// v1 の部屋 (viewer_id が来ない) では viewer_id = '' の 1 人として同じ道を通る。
//
// 生かし方: cam-room への 20 秒ごとの keepalive (lib/signaling.js) が worker のアイドル期限を延ばす。
// それでも止まったとき (Chrome の都合・更新) は、状態をメモリに頼らず設定から繋ぎ直す:
// worker が起きるたびに top level で sync() し、起こす口は onStartup / onInstalled / 30 秒ごとの alarm / 設定の変更。
//
// 何をどこへ配るか (拠点 ID = 担当カメラの id、RTSP URL) は手で入れない: 点呼の PWA (alc.ippoan.org) が
// chrome.runtime.sendMessage で渡す鍵 (role=device-cam-host、TTL 900 秒) で担当カメラを引く (lib/config.js)。
// 鍵はメモリにだけ持ち、cam-room に入るときに ?token= で付ける (鍵の更新では今の接続を切らず、次に繋ぐときに使う)。
// 担当カメラの写し (パスワード以外) は storage.local、パスワードは storage.session (メモリ) に置くので、
// 鍵が切れても・service worker が止まっても配信は続く。v0.3.0 の手入力の設定は DB から引けるまでの間だけ使い、引けたら消す。
//
// 複数のカメラ (0.5.0〜): 担当カメラが何台でも、1 台ごとに cam-room の接続 1 本と host (= RTSP 1 本) 1 プロセスを持つ
// (Relay をカメラ id ごとに 1 つ)。host は 1 プロセス 1 カメラのまま (排他の印・自己更新・TEARDOWN がプロセス単位)。
// 状態の上位の欄 (assigned・rank・standby・host・signal・camera・viewers) は先頭 (最上位) のカメラのもの (0.4.x と同じ形)、
// 全部のカメラは cameras に並べる。NVR のようにカメラが同じ host:port でパスだけ違っても、印はパスごと (host/src/lock.rs)。
//
// 配信担当の順位: 担当カメラの rank (1 = 主) を cam-room に ?rank= で付ける。上位の端末が配信中なら cam-room が閉じて
// (4011 / 上位が来たら 4010) 待機に回り、30〜60 秒おきに入り直す (lib/signaling.js)。状態の rank / standby で見える。
//
// 点呼の画面から: 同じ PWA (alc.ippoan.org) が {type:'cam_status'} で状態を読み、{type:'cam_control', action} で
// 停止/開始・更新確認・担当カメラの取り直しをする (拠点 PC は点呼を PWA で開いていてパネルが見えないため)。
// 中身はパネルと同じ (状態 = status、停止/開始 = storage.local の enabled、更新確認 = checkHostUpdate)。docs/extension-messages.md
//
// 画面共有のマウス (0.5.2〜。host が本物のカーソルを動かし押すのは 0.5.3〜): 拠点 PC の画面共有を見ている管理者のマウスを、同じ PC の alc の画面が {type:'cam_pointer'} で
// 渡してくる。配信中の host があればそこへ stdin の pointer で、無ければ (カメラの無い PC・停止中) ポインタのためだけに host を
// 起動して渡し、最後の 1 通から POINTER_IDLE_MS で切る。カーソルを動かし押すのは host (Windows)。docs/extension-messages.md
//
// IDIS の NVR の録画 (0.5.8〜): パネルの「IDIS 録画の取り出し」から {type:'idis', action} が、
// 点呼の PWA の「録画データの取り出し」から {type:'cam_idis', action} (0.5.9〜) が来る。このためだけに host を起動し
// (カメラの host とは別)、一覧と取り出しを頼む。接続先と資格情報は host の idis.json にだけある。lib/idis.js
//
// 旧アルコール検知機の記録 (0.5.18〜): 検知機の PC で開いた alc の画面が {type:'legacy_alc_read', dir} で頼む。このためだけに host を
// 起動して直近 7 日分のファイルを読み、そのまま返す (画面が表にして、見ている別の PC へ返す)。Chrome 109・担当カメラの無い PC で使う。
// そのフォルダは {type:'legacy_alc_pick'} (0.5.20〜) で、host が出す Windows の窓から選べる。docs/extension-messages.md
//
// 印刷 (0.5.22〜): 点呼の画面が {type:'print_pdf', printer, pdf_base64, job_name, sides (0.5.23〜), fit (0.5.24〜), protocol (0.5.26〜)} で頼む。宛先 (LAN のプリンター) を検めてから、
// このためだけに host を起動して PDF を IPP (か LPR) でプリンターへ送らせる。docs/extension-messages.md
// 機種名 (0.5.27〜): {type:'printer_info', printer} で、host にプリンターの機種名と扱える形式を IPP で聞かせる。docs/extension-messages.md
//
// 端末の復旧 (0.5.30〜): {type:'flash_device', target, serial} で、USB の端末のファームを host に書き直させる (中身が空・書きかけの端末は
// ブラウザから書けない)。ファームは host が公開中の物を取る。docs/extension-messages.md
// パネルの「Station C6 を復旧」は、点呼の画面を退かしてから同じ物を頼む。lib/recover.js
//
// 携帯で点呼 (0.5.28〜): 点呼の画面が port 'phone-tenko' でつないでいる間だけ、このためだけの host がビーコンを出す。lib/phone-tenko.js
//
// Windows のログ (0.5.33〜): {type:'windows_log_read', from_ms, to_ms} で、この PC の System ログのうち USB・電源・起動・ドライバ・ネットワークの
// 行だけを host に読ませる。種類は host が決めていて、選べるのは期間だけ。docs/extension-messages.md
//
// つながっている機械 (0.5.34〜): {type:'usb_ports'} で、この PC の COM ポートと USB の機械 (VID/PID・問題の番号) を host に並べさせる。
// シリアル番号は返さない。docs/extension-messages.md
//
// 自己更新: 6 時間ごと (最初は 10 分後) とパネル・点呼の画面の「今すぐ確認」で host に update_check を送る。
// 配信中なら動いている host へ、そうでなければ (停止・待機・担当カメラ待ち) 確認のためだけに起動し、答えが来たら切る。
// host は自分の exe と、この拡張のフォルダ (%LOCALAPPDATA%\alc-cam\extension、見る人が居ない時だけ) を Release の版に入れ替える。
// exe を入れ替えた配信中の host は、見る人が居ないときに restart を言って終わり、ここ (lib/host.js) がすぐ起動し直す。
// 拡張はディスクの manifest.json の版が動いている版と違えば chrome.runtime.reload() で読み込み直す。

import { HOST_NAME, Host } from './lib/host.js';
import { idisInit, idisRequest } from './lib/idis.js';
import { connectPhoneTenko } from './lib/phone-tenko.js';
import { notePwaTab, recover } from './lib/recover.js';
import { CamRoom } from './lib/signaling.js';
import { CONTROL_ACTIONS, fetchMine, fromPwa, parsePointerMessage, parseTokenMessage, printerAddr, redactRtsp, rtspUrl, tokenSub } from './lib/config.js';
import { LEGACY_KEYS, LEGACY_PASSWORD_KEY, PASSWORDS_KEY, STATUS_KEY, loadSettings, setEnabled } from './lib/settings.js';

const ALARM = 'alc-cam-watchdog';
// cam-room に入れてから host (RTSP) を起動するまで。同位・上位の端末が配信中だと cam-room は受け入れてすぐ 4011 で
// 閉じるので、その間に RTSP を張らない (待機の端末はカメラに触らない)。見る人が来たら待たずに起動する
const HOST_WARM_DELAY_MS = 1_500;
const UPDATE_ALARM = 'alc-cam-host-update';
// 新しい拡張を見る人が居る間は待たせた (host の update の extension_deferred) とき、確認し直すまでの分。
// 0.4.9〜の host は見る人が 0 人になったところで自分から入れる (extension_on_idle) ので予約しない
const UPDATE_RETRY_ALARM = 'alc-cam-host-update-retry';
const UPDATE_RETRY_MIN = 2;
const UPDATE_FIRST_MIN = 10;
const UPDATE_PERIOD_MIN = 6 * 60;
// 確認のためだけに起動した host を諦めるまで (exe のダウンロード込み)
const UPDATE_TIMEOUT_MS = 10 * 60_000;
const UPDATE_LEGACY_MS = 30_000;

// サイドパネル (Chrome 114〜、アイコンで開くのは 116〜) が無い Chrome (Windows 7 の Chrome 109 等) は、同じ画面をポップアップで出す。
// その Chrome では画面共有のマウス操作 (cam_pointer) だけを使う: カメラ配信は cam-room の WebSocket の keepalive で
// service worker を生かしている (WebSocket の通信で worker が止められなくなるのは Chrome 116〜) ので、116 未満では配信しない
if (chrome.sidePanel?.setPanelBehavior) {
  chrome.sidePanel
    .setPanelBehavior({ openPanelOnActionClick: true })
    .catch((e) => console.error('sidePanel.setPanelBehavior', e));
} else {
  chrome.action.setPopup({ popup: 'panel.html' }).catch((e) => console.error('action.setPopup', e));
}

export function roomUrl(s, token) {
  const url = new URL(`${s.signalingUrl}/cam-room/${encodeURIComponent(s.siteId)}`);
  url.searchParams.set('role', 'device');
  url.searchParams.set('proto', '2');
  if (s.rank) url.searchParams.set('rank', String(s.rank));
  if (token) url.searchParams.set('token', token);
  return url.toString();
}

// ---- 鍵 (メモリだけ) --------------------------------------------------------

/** @type {null | {value: string, exp: number}} */
let token = null;
const liveToken = () => (token && token.exp > Date.now() ? token.value : '');

// ---- 状態 (パネルが storage.session を読む) -------------------------------

/** カメラ 1 台ぶんの状態 (cameras の 1 行。上位の欄には先頭のカメラのものを写す) */
const idleCamera = () => ({
  signal: ['停止', ''],
  host: ['停止', ''],
  camera: ['-', ''],
  /** @type {{ok: boolean, message: string}[]} */
  viewers: [],
  standby: false,
});

const status = {
  /** 鍵の期限 (ミリ秒) と sub。鍵そのものは書かない */
  tokenExp: 0,
  tokenSub: '',
  config: ['-', ''],
  /** 配っている (配る) 担当カメラ。決まっていなければ null。複数なら先頭 (最上位) */
  assigned: null,
  /** 担当カメラの配信の順位 (1 = 主)。順位を知らない (手入力・古い ingest) なら 0。複数なら先頭のカメラの */
  rank: 0,
  /** 上位の端末が配信中で、cam-room に入れず待っている (先頭のカメラ) */
  standby: false,
  /** host の版 (起動したか更新の確認で分かったら) */
  hostVersion: '',
  signal: ['停止', ''],
  host: ['停止', ''],
  camera: ['-', ''],
  /** @type {{ok: boolean, message: string}[]} */
  viewers: [],
  /**
   * 担当カメラ全部 (0.5.0〜)。並びは順位の順
   * @type {{id: string, name: string, rank: number, standby: boolean, signal: [string, string], host: [string, string], camera: [string, string], viewers: {ok: boolean, message: string}[]}[]}
   */
  cameras: [],
  update: ['-', ''],
  /** 最後の更新確認の結果 (host の update の state か 'error') と時刻 (ミリ秒) */
  updateState: '',
  updateAt: 0,
  /** @type {null | {message: string, at: number}} 直近のエラー */
  lastError: null,
};

const noteError = (message) => report({ lastError: { message, at: Date.now() } });

function report(patch) {
  Object.assign(status, patch);
  chrome.storage.session.set({ [STATUS_KEY]: status }).catch((e) => console.warn('storage.session', e));
}

/** 中継 (カメラごと) の状態を cameras に並べ、先頭のものを上位の欄 (0.4.x と同じ形) に写す */
function publishRelays() {
  const cams = [...relays.values()].map((r) => ({ id: r.settings.siteId, name: r.settings.name, rank: r.settings.rank || 0, ...r.state, viewers: r.state.viewers.map((v) => ({ ...v })) }));
  const head = cams[0] ?? { ...idleCamera() };
  report({
    cameras: cams,
    standby: head.standby,
    signal: head.signal,
    host: head.host,
    camera: head.camera,
    viewers: head.viewers,
  });
}

// ---- 中継 -----------------------------------------------------------------

class Relay {
  constructor(s) {
    this.settings = s;
    /** このカメラの状態 (status.cameras の 1 行) */
    this.state = idleCamera();
    /** viewer_id → 映像の状態 {ok, message} */
    this.viewers = new Map();
    this.host = null;
    this.hostReady = false;
    this.warmTimer = null;

    this.room = new CamRoom({
      url: () => roomUrl(s, liveToken()),
      standbyRetryMs: s.standbyRetryMs,
      onState: (state, detail) => {
        if (state === 'standby') {
          // 待機へ移った (4011 / 4010): host を止めてカメラへ TEARDOWN。配信は上位の端末が持つ
          if (this.host || this.warmTimer) {
            this.stopHost();
            this.set({ host: ['停止 (待機中)', ''], camera: ['-', ''] });
          }
          return this.set({ standby: true, signal: [detail, 'ok'] });
        }
        if (state === 'open') this.warmHostSoon();
        const label = { connecting: '接続中…', open: '接続済み', closed: '切断' }[state];
        this.set({ standby: false, signal: [detail ? `${label} (${detail})` : label, state === 'open' ? 'ok' : state === 'closed' ? 'warn' : ''] });
      },
      onMessage: (msg) => this.onRoom(msg),
    });
  }

  /** このカメラの状態を変えて、パネルと点呼の画面へ出す */
  set(patch) {
    Object.assign(this.state, patch);
    publishRelays();
  }

  /** エラーの添え書きにカメラの名前を付ける */
  note(message) {
    noteError(`${this.settings.name}: ${message}`);
  }

  start() {
    this.set({ host: ['停止 (cam-room に入ってから起動)', ''], camera: ['-', ''], viewers: [] });
    this.room.start();
  }

  // 配信中 (cam-room に入れて待機中でない) なら、見る人が居なくても host を起動して RTSP を張っておく
  warmHostSoon() {
    clearTimeout(this.warmTimer);
    this.warmTimer = setTimeout(() => {
      this.warmTimer = null;
      if (!this.room.standby && this.room.ws?.readyState === WebSocket.OPEN) this.ensureHost();
    }, HOST_WARM_DELAY_MS);
  }

  ensureHost() {
    clearTimeout(this.warmTimer);
    this.warmTimer = null;
    if (this.host) return;
    this.hostReady = false;
    this.set({ host: ['起動中…', ''] });
    this.host = new Host({
      // name: 録画の画面のカメラ名 (SD のいちばん上のフォルダを選ぶ手がかり。0.5.15〜。古い host は読まない)
      config: { rtsp_url: this.settings.rtspUrl, stun: this.settings.stun, name: this.settings.name ?? '' },
      onMessage: (msg) => this.onHost(msg),
      onDown: (reason, expected) => {
        this.hostReady = false;
        for (const v of this.viewers.values()) Object.assign(v, { ok: false, message: 'host 停止' });
        if (expected) this.set({ host: ['起動し直し中 (自己更新)', ''] });
        else {
          this.set({ host: [`停止: ${reason}`, 'warn'] });
          this.note(`host: ${reason}`);
        }
        this.renderViewers();
      },
    });
    this.host.start();
  }

  // port を切る = host の stdin が閉じ、host はカメラへ TEARDOWN してから終わる
  stopHost() {
    clearTimeout(this.warmTimer);
    this.warmTimer = null;
    this.host?.stop();
    this.host = null;
    this.hostReady = false;
  }

  toHost(msg) {
    if (this.hostReady) this.host.send(msg);
  }

  onRoom(msg) {
    const viewerId = msg.viewer_id ?? '';
    switch (msg.type) {
      case 'peer_joined':
        if (msg.role !== 'admin') return;
        this.viewers.set(viewerId, { ok: false, message: '接続待ち' });
        this.renderViewers();
        // 起動中なら ready を受けたところで居る全員ぶん start を送る
        this.ensureHost();
        this.toHost({ type: 'start', viewer_id: viewerId });
        break;
      case 'peer_left':
        if (msg.role !== 'admin' || !this.viewers.delete(viewerId)) return;
        this.renderViewers();
        // その人の PeerConnection だけ畳む (最後の 1 人でも RTSP は張ったまま)
        this.toHost({ type: 'stop', viewer_id: viewerId });
        break;
      case 'room_closed':
        // cam-room の WebSocket が切れた = 見る人は全員居なくなったものとして畳む。host は待機に移ったときだけ止める
        for (const id of this.viewers.keys()) this.toHost({ type: 'stop', viewer_id: id });
        this.viewers.clear();
        this.renderViewers();
        break;
      case 'sdp_answer':
        this.toHost({ type: 'sdp_answer', viewer_id: viewerId, sdp: msg.sdp });
        break;
      case 'ice_candidate':
        this.toHost({ type: 'ice_candidate', viewer_id: viewerId, candidate: msg.candidate });
        break;
      case 'error':
        console.warn('cam-room:', msg.message);
        this.note(`cam-room: ${msg.message}`);
        break;
    }
  }

  onHost(msg) {
    switch (msg.type) {
      case 'ready':
        this.hostReady = true;
        report({ hostVersion: msg.version });
        this.set({ host: [`起動 (v${msg.version})`, 'ok'] });
        // 起動直後・host が落ちて起動し直したとき、見る人がまだ居れば offer を作らせる
        for (const id of this.viewers.keys()) this.host.send({ type: 'start', viewer_id: id });
        break;
      case 'restart':
        // 自己更新した exe で起動し直す (host はこの後 TEARDOWN して終わり、lib/host.js が待たずに起動し直す)
        console.log('[host]', msg.message);
        this.set({ host: ['起動し直し中 (自己更新)', ''] });
        break;
      case 'sdp_offer':
        // viewer_id '' は v1 の部屋 (DO が宛先を 1 人と決めている)
        this.room.send(msg.viewer_id ? { type: 'sdp_offer', viewer_id: msg.viewer_id, sdp: msg.sdp } : { type: 'sdp_offer', sdp: msg.sdp });
        break;
      case 'camera':
        this.set({ camera: [msg.message, msg.ok ? 'ok' : 'warn'] });
        break;
      case 'peer': {
        const id = msg.viewer_id ?? '';
        const v = this.viewers.get(id);
        if (!v) return;
        // host がその人の PeerConnection を畳んだ (切れた・繋がらなかった、0.4.7〜)。cam-room の peer_left が来ない
        // (見る側が PeerConnection だけ閉じた・WebSocket が黙って切れた) ままでも見る人の数に残さない。
        // 同じ人が入り直せば peer_joined でまた足す
        if (msg.closed) this.viewers.delete(id);
        else Object.assign(v, { ok: msg.ok, message: msg.message });
        this.renderViewers();
        break;
      }
      case 'log':
        console.log(`[host ${this.settings.name}]`, msg.message);
        break;
      case 'update':
        reportUpdate(msg);
        break;
    }
  }

  renderViewers() {
    this.set({ viewers: [...this.viewers.values()].map((v) => ({ ...v })) });
  }

  stop() {
    this.room.stop();
    this.stopHost();
  }
}

// ---- host の自己更新 -------------------------------------------------------

/** host の `update` を表示の [文言, class] にする */
export function updateLabel(msg, now = new Date()) {
  const v = `拡張 v${chrome.runtime.getManifest().version}・host v${msg.current}`;
  const at = now.toLocaleString('ja-JP', { month: 'numeric', day: 'numeric', hour: '2-digit', minute: '2-digit' });
  switch (msg.state) {
    case 'checking':
      return [`${v}: 確認中…`, ''];
    case 'latest':
      return [`${v} (最新、${at} 確認)${msg.message ? `。${msg.message}` : ''}`, 'ok'];
    case 'installed':
      return [`${v}: ${msg.message}`, 'ok'];
    case 'deferred':
    case 'unsupported':
      return [`${v}: ${msg.message}`, ''];
    default:
      return [`${v}: 更新に失敗 (${msg.message})。今の版で動きます`, 'warn'];
  }
}

/** @returns {boolean} 確認が終わった (checking 以外) */
function reportUpdate(msg) {
  report({ update: updateLabel(msg), hostVersion: msg.current, updateState: msg.state, updateAt: Date.now() });
  if (msg.state === 'error') noteError(`更新: ${msg.message}`);
  if (msg.state === 'checking') return false;
  // 新しい拡張を見る人が居る間は待たせた: 0.4.9〜の host (extension_on_idle) は見る人が 0 人になったところで自分から入れる。
  // それより前の host には、6 時間待たずに確認し直す (まだ居ればまた待ちになり、また予約する)
  if (msg.extension_deferred && !msg.extension_on_idle) chrome.alarms.create(UPDATE_RETRY_ALARM, { delayInMinutes: UPDATE_RETRY_MIN });
  else if (msg.extension_deferred) chrome.alarms.clear(UPDATE_RETRY_ALARM);
  // この確認で host が拡張を入れ替えた (見る人 0 人か、見る側の強制): 見る人が居ても読み込み直す
  reloadIfUpdatedOnDisk(msg.extension_installed === true);
  return true;
}

// host が拡張のフォルダを入れ替えていたら (ディスクの manifest.json の版が動いている版と違う) 読み込み直す。
// 見る人が居る間は待つ (host も見る人が居る間は入れ替えない。次の確認か worker の起き直しで拾う)。
// `now`: host がたった今入れ替えた (host が見る人を数えて決めたこと、または強制) ので待たない。版が同じでも読み込み直す
// (manifest を Chrome の版に合わせて書き換えた。host は違うときだけ書き換えるので、読み込み直しは 1 回で終わる)
async function reloadIfUpdatedOnDisk(now = false) {
  // 端末に書いている間は読み込み直さない (host が途中で終わる)。次の alarm で拾う
  if (flashing) return;
  try {
    const disk = await (await fetch(chrome.runtime.getURL('manifest.json'), { cache: 'no-store' })).json();
    if (!now && (disk.version === chrome.runtime.getManifest().version || viewerCount())) return;
    console.log(`拡張を v${disk.version} に読み込み直します`);
    chrome.runtime.reload();
  } catch (e) {
    console.warn('manifest.json', e);
  }
}

// 拡張の中で終わった確認の失敗 (host の答えが無い)
function updateFailed(label) {
  report({ update: [label, 'warn'], updateState: 'error', updateAt: Date.now() });
  noteError(label);
}

/** @returns {string} 何をしたか (点呼の画面に返す) */
function checkHostUpdate() {
  // host は拡張の manifest をこの Chrome の版に合わせる (114 未満はサイドパネルを知らず、注意が出る。0.5.21〜)
  const updateCheck = { type: 'update_check', ...(chromeMajor && { chrome: chromeMajor }) };
  // カメラが複数でも、確認と exe の入れ替えは 1 つの host に任せる (同じ exe を 2 つの host が同時に入れ替えない)。
  // 他の host は古い版のまま動き続け、次に起動し直したとき (待機・停止・Chrome の再起動・拡張の読み込み直し) に新しい exe で動く
  const ready = [...relays.values()].find((r) => r.hostReady);
  if (ready) {
    ready.host.send(updateCheck);
    return `確認を始めました (配信中の host: ${ready.settings.name})`;
  }
  // 配信の host が起動中: 次の回に回す
  if ([...relays.values()].some((r) => r.host)) return 'host の起動中です。次の回 (6 時間ごと) か、少し待ってもう一度';
  const port = chrome.runtime.connectNative(HOST_NAME);
  const timer = setTimeout(() => {
    updateFailed('更新の確認が終わりません (中断)');
    port.disconnect();
  }, UPDATE_TIMEOUT_MS);
  // 自己更新を知らない古い host は update を返さない
  let heard = false;
  const legacy = setTimeout(() => {
    if (heard) return;
    clearTimeout(timer);
    updateFailed('この host は自己更新に対応していません (alc-cam.msi で入れ直してください)');
    port.disconnect();
  }, UPDATE_LEGACY_MS);
  port.onMessage.addListener((msg) => {
    if (msg.type !== 'update') return;
    heard = true;
    clearTimeout(legacy);
    if (reportUpdate(msg)) {
      clearTimeout(timer);
      port.disconnect();
    }
  });
  port.onDisconnect.addListener(() => {
    clearTimeout(timer);
    clearTimeout(legacy);
    updateFailed(`更新を確認できません: ${chrome.runtime.lastError?.message ?? 'host が終了しました'}`);
  });
  port.postMessage(updateCheck);
  return '確認を始めました (確認のためだけに host を起動)';
}

// ---- 設定から繋ぐ (何度呼んでもよい) -------------------------------------

/** カメラ id → 中継。並びは担当カメラの順 (順位の順) */
const relays = new Map();
/** カメラ id → その中継を作った設定 (JSON)。同じなら繋ぎ直さない */
const relayKeys = new Map();
// worker は止まって起き直すたびに状態が空に戻る (Chrome 109 では 30 秒ごと)。前の worker が書いた host の版と更新の結果だけは引き継ぐ
let chain = chrome.storage.session
  .get(STATUS_KEY)
  .then(({ [STATUS_KEY]: prev }) => {
    if (!status.hostVersion && prev?.hostVersion) status.hostVersion = prev.hostVersion;
    if (!status.updateState && prev?.updateState && prev.updateState !== 'checking') {
      Object.assign(status, { update: prev.update, updateState: prev.updateState, updateAt: prev.updateAt });
    }
  })
  .catch((e) => console.warn('storage.session', e));

/** 全部のカメラの見る人の数 */
const viewerCount = () => [...relays.values()].reduce((n, r) => n + r.viewers.size, 0);

/** カメラ配信に要る Chrome の版 (WebSocket の通信で service worker が止められなくなるのは 116〜) */
const CAMERA_MIN_CHROME = 116;
const chromeMajor = Number(/Chrome\/(\d+)/.exec(globalThis.navigator?.userAgent ?? '')?.[1] ?? 0);
/** この Chrome でカメラ配信をする (版が読めなければする) */
const CAMERA_CHROME_OK = !chromeMajor || chromeMajor >= CAMERA_MIN_CHROME;
const CAMERA_CHROME_NOTE = `カメラ配信は Chrome ${CAMERA_MIN_CHROME} 以降です (この Chrome ${chromeMajor} では画面共有のマウス操作だけ使えます)`;

// 担当カメラの取得の失敗・配らないカメラ (写しのまま配信を続けるときの添え書き)
let configNote = '';
// 最後の担当カメラの取得が失敗した (カメラが 0 台のとき、取れなかったのか本当に無いのかを分ける)
let configFailed = false;

/**
 * 配る先を決める。cams は配るカメラ (順位の順)、決まらなければ wait に理由。
 * known は担当と分かっているカメラ全部 (パスワード待ちも含む。状態の assigned に出す)
 * @returns {Promise<{enabled: boolean, cams: object[], known: {id: string, name: string, rank: number}[], wait?: string}>}
 */
async function resolve() {
  const s = await loadSettings();
  // Chrome 116 未満 (Windows 7 の Chrome 109 等) ではカメラ配信をしない (担当カメラがあっても繋がない)。警告にはしない
  if (!CAMERA_CHROME_OK) return { enabled: s.enabled, cams: [], known: [], wait: CAMERA_CHROME_NOTE };
  const base = { signalingUrl: s.signalingUrl, stun: s.stun, standbyRetryMs: s.standbyRetryMs };
  const cameras = s.cameras?.length ? s.cameras : s.camera ? [s.camera] : [];
  if (cameras.length) {
    const pws = (await chrome.storage.session.get(PASSWORDS_KEY))[PASSWORDS_KEY] ?? {};
    const cams = [];
    const waiting = [];
    const known = cameras.map((c) => ({ id: c.id, name: c.name, rank: c.rank || 0 }));
    for (const c of cameras) {
      if (pws[c.id] === undefined) waiting.push(c.name);
      else cams.push({ ...base, name: c.name, siteId: c.id, rank: c.rank || 0, rtspUrl: rtspUrl(c.rtsp, pws[c.id]) });
    }
    if (!cams.length) return { enabled: s.enabled, cams, known, wait: `${waiting.join('・')}: パスワード待ち (点呼の画面から鍵が届くまで)` };
    return { enabled: s.enabled, cams, known };
  }
  const legacy = await chrome.storage.local.get(LEGACY_KEYS);
  if (legacy.siteId && legacy.rtspUrl) {
    const name = `${legacy.siteId} (v0.3.0 の手入力。DB から引けたら切り替わります)`;
    return { enabled: s.enabled, cams: [{ ...base, name, siteId: legacy.siteId, rtspUrl: legacy.rtspUrl }], known: [{ id: legacy.siteId, name, rank: 0 }] };
  }
  return { enabled: s.enabled, cams: [], known: [], wait: '担当カメラ待ち (点呼の画面を開くと届きます)' };
}

/**
 * カメラが 1 台も無い PC (運行管理者席など)。配信しないのは正常なので警告色にしない
 * (この PC でも画面共有のマウス操作 (cam_pointer) は使える)。取得の失敗・パスワード待ちは警告のまま
 */
const noCameraPc = (r) => !r.known.length && !configFailed;

/** 配るカメラの名前 (状態の「担当カメラ」の欄) */
function configLabel(r) {
  if (!CAMERA_CHROME_OK) return [r.wait, ''];
  if (r.wait && !r.cams.length) return [configNote || r.wait, noCameraPc(r) ? '' : 'warn'];
  const names = r.cams.map((c) => c.name).join('・');
  const head = r.cams.length > 1 ? `${r.cams.length} 台: ${names}` : names;
  return configNote ? [`${head} (${configNote})`, 'warn'] : [head, 'ok'];
}

async function sync() {
  const r = await resolve();
  const head = r.known[0];
  report({
    tokenExp: token?.exp ?? 0,
    tokenSub: token ? tokenSub(token.value) : '',
    assigned: head ? { id: head.id, name: head.name } : null,
    rank: head?.rank || 0,
    config: configLabel(r),
  });
  const want = r.enabled ? r.cams : [];
  const keep = new Set(want.map((c) => c.siteId));
  // 外れたカメラ・設定が変わったカメラの中継を畳む (変わっていないカメラはそのまま = 見ている人を切らない)
  for (const [id, relay] of relays) {
    const c = want.find((x) => x.siteId === id);
    if (!keep.has(id) || relayKeys.get(id) !== JSON.stringify(c)) {
      relay.stop();
      relays.delete(id);
      relayKeys.delete(id);
    }
  }
  // 新しいカメラの中継を作る。並び (Map の挿入順) を担当カメラの順に揃える
  const ordered = new Map();
  for (const c of want) {
    let relay = relays.get(c.siteId);
    if (!relay) {
      relay = new Relay(c);
      relayKeys.set(c.siteId, JSON.stringify(c));
      ordered.set(c.siteId, relay);
      relay.start();
    } else ordered.set(c.siteId, relay);
  }
  relays.clear();
  for (const [id, relay] of ordered) relays.set(id, relay);
  publishRelays();
  if (!r.enabled) return report({ signal: ['停止 (パネルで開始)', ''] });
  if (!r.cams.length) return report({ signal: noCameraPc(r) || !CAMERA_CHROME_OK ? ['配るカメラなし', ''] : ['担当カメラ待ち', 'warn'] });
}

const resync = () =>
  (chain = chain.then(sync).catch((e) => {
    console.error('sync', e);
    noteError(`繋ぎ直し: ${e.message}`);
  }));

// 鍵で担当カメラを引き直す。変わったカメラだけ resync が繋ぎ直す (同じなら今の接続のまま)
/** @returns {Promise<{ok: boolean, message: string}>} */
async function refreshConfig() {
  const t = liveToken();
  if (!t) return { ok: false, message: '鍵がありません (点呼の画面が鍵を渡すまで待ってください)' };
  const s = await loadSettings();
  try {
    const r = await fetchMine(s.apiUrl, t);
    configNote = r.cameras.length ? r.skipped.join(' / ') : r.reason;
    // 0 台でも、紐づいているのに配れないカメラ (RTSP 未設定等) があれば警告
    configFailed = !r.cameras.length && r.skipped.length > 0;
    // パスワードを先に置く (local の変更で動く resync が新旧の混ざった設定を読まないように)
    await chrome.storage.session.set({ [PASSWORDS_KEY]: r.passwords });
    await chrome.storage.session.remove(LEGACY_PASSWORD_KEY);
    await chrome.storage.local.set({ cameras: r.cameras, camera: null });
    if (r.cameras.length) await chrome.storage.local.remove(LEGACY_KEYS);
  } catch (e) {
    configNote = `${e.message}。前の設定のまま`;
    configFailed = true;
    noteError(configNote);
  }
  await resync();
  return { ok: !configNote, message: configNote || '担当カメラを取り直しました' };
}

// ---- 点呼の画面 (alc.ippoan.org) から ----------------------------------------

/** パネルと同じ状態に版と「停止」を添える (鍵の中身・パスワード・RTSP の URL は入れない) */
async function snapshot() {
  const { enabled } = await loadSettings();
  const st = { ...status, version: chrome.runtime.getManifest().version, enabled, tokenLive: !!liveToken() };
  return JSON.parse(redactRtsp(JSON.stringify(st)));
}

async function control(action) {
  switch (action) {
    case 'stop':
    case 'start':
      await setEnabled(action === 'start');
      await resync();
      return { ok: true, message: action === 'start' ? '開始しました' : '停止しました' };
    case 'update_check':
      return { ok: true, message: checkHostUpdate() };
    case 'refetch':
      return refreshConfig();
  }
}

// ---- 画面共有のマウス -------------------------------------------------------

/** ポインタのためだけに起動した host を、最後の 1 通からこれだけ待って切る */
const POINTER_IDLE_MS = 10_000;
/** ポインタのためだけに起動した host の port (カメラの host が無いときだけ) */
let pointerPort = null;
let pointerIdle = null;

function closePointerHost() {
  clearTimeout(pointerIdle);
  pointerIdle = null;
  pointerPort?.disconnect();
  pointerPort = null;
}

/** @returns {'camera' | 'pointer-host'} どの host へ渡したか */
function sendPointer(viewerId, pointer) {
  const msg = { type: 'pointer', viewer_id: viewerId, pointer };
  // 配信中の host が居ればそこへ (PC の中でカーソルを動かすのは 1 つの host だけ。host 同士の印で決まる)
  const ready = [...relays.values()].find((r) => r.hostReady);
  if (ready) {
    closePointerHost();
    ready.host.send(msg);
    return 'camera';
  }
  if (!pointerPort) {
    const port = chrome.runtime.connectNative(HOST_NAME);
    port.onMessage.addListener((m) => {
      if (m.type === 'log') console.log('[host pointer]', m.message);
    });
    port.onDisconnect.addListener(() => {
      void chrome.runtime.lastError;
      if (pointerPort !== port) return;
      clearTimeout(pointerIdle);
      pointerPort = null;
    });
    pointerPort = port;
  }
  pointerPort.postMessage(msg);
  clearTimeout(pointerIdle);
  pointerIdle = setTimeout(closePointerHost, POINTER_IDLE_MS);
  return 'pointer-host';
}

// ---- 旧アルコール検知機の記録 ----------------------------------------------

const LEGACY_READ_TIMEOUT_MS = 10_000;
// host は 4 分半で窓を閉じて取り消しを返す。Chrome は 1 件の処理が 5 分を超えた service worker を止めるので、その手前で諦める
const LEGACY_PICK_TIMEOUT_MS = 285_000;

/**
 * host を 1 回だけ起動して msg を頼み、答えが来たら切る。host が動いている間は port が worker を生かす (Chrome 105〜)。
 * @param {(m: object) => object | undefined} parse その要求の答えなら返事に直す
 * @param {number | undefined} tabId 頼んだ画面のタブ。閉じたら待たずに切る (host も終わる)
 */
function askHost(msg, parse, { timeoutMs, timeoutError, tabId }) {
  return new Promise((resolve) => {
    const id = crypto.randomUUID();
    const port = chrome.runtime.connectNative(HOST_NAME);
    const finish = (r) => {
      clearTimeout(timer);
      chrome.tabs.onRemoved.removeListener(onRemoved);
      port.disconnect();
      resolve(r);
    };
    const fail = (error) => finish({ ok: false, error });
    const timer = setTimeout(() => fail(timeoutError), timeoutMs);
    const onRemoved = (closed) => closed === tabId && fail('画面が閉じました');
    chrome.tabs.onRemoved.addListener(onRemoved);
    port.onMessage.addListener((m) => {
      if (m.type === 'ready') report({ hostVersion: m.version });
      // 頼んだのはこの 1 通だけなので、読めないと言われたら要求を知らない古い host
      if (m.type === 'log' && m.message?.startsWith('読めないメッセージ')) fail('host が古いので使えません。host を更新してください');
      if (m.id !== id) return;
      if (['legacy_alc_error', 'print_error', 'windows_log_error', 'usb_ports_error'].includes(m.type)) return fail(m.message);
      const r = parse(m);
      if (r) finish(r);
    });
    port.onDisconnect.addListener(() => fail(`host に繋がりません: ${chrome.runtime.lastError?.message ?? 'host が終了しました'}`));
    port.postMessage({ ...msg, id });
  });
}

/** dir の下の tdata・tdata_old と dir 直下の、直近 7 日分を読む */
async function readLegacyAlc(dir, tabId) {
  if (typeof dir !== 'string' || !dir.trim() || dir.length > 500) return { ok: false, error: 'フォルダは 1〜500 文字で指定してください' };
  return askHost(
    { type: 'legacy_alc_read', dir },
    (m) => m.type === 'legacy_alc_files' && { ok: true, files: m.files, skipped: m.skipped },
    { timeoutMs: LEGACY_READ_TIMEOUT_MS, timeoutError: 'host から答えがありません。共有フォルダなら、相手の PC が動いているか確かめてください', tabId },
  );
}

/** Windows のフォルダ選択の窓で選んでもらう。取り消しは dir: null */
async function pickLegacyAlc(dir = '', tabId) {
  if (typeof dir !== 'string' || dir.length > 500) return { ok: false, error: 'フォルダは 500 文字までで指定してください' };
  return askHost(
    { type: 'legacy_alc_pick', dir },
    (m) => m.type === 'legacy_alc_picked' && { ok: true, dir: m.dir },
    { timeoutMs: LEGACY_PICK_TIMEOUT_MS, timeoutError: 'フォルダを選ぶ窓から答えがありません', tabId },
  );
}

// ---- 印刷 ------------------------------------------------------------------

// host はプリンターの答えを 100 秒まで待つ
const PRINT_TIMEOUT_MS = 120_000;
// host が 1 通で受けるのは 32MB まで (host/src/native.rs の MAX_IN)。ほかの欄の分を残す
const MAX_PDF_BASE64 = 32 * 1024 * 1024 - 64 * 1024;
// IPP の sides の keyword (host はそのままプリンターへ付ける)
const PRINT_SIDES = ['one-sided', 'two-sided-long-edge', 'two-sided-short-edge'];
// 送り方 (0.5.26〜): ipp は 631 へ IPP、lpr は同じ IP の 515 へ LPR (片面両面・縮小は送れない)
const PRINT_PROTOCOLS = ['ipp', 'lpr'];

/** PDF をプリンターへ送る。宛先が違えば host を起動しない。画面が閉じても送り終えるまで待つ (途中で切るとプリンターに半端な PDF が残る) */
async function printPdf(msg) {
  const printer = printerAddr(msg.printer);
  if (!printer) return { ok: false, error: 'invalid_printer' };
  const { pdf_base64: pdf, job_name: jobName = '', sides = 'one-sided', fit = true, protocol = 'ipp' } = msg;
  if (typeof pdf !== 'string' || !pdf || pdf.length > MAX_PDF_BASE64) return { ok: false, error: 'invalid_pdf' };
  if (typeof jobName !== 'string' || jobName.length > 200) return { ok: false, error: 'invalid_job_name' };
  // 片面・両面 (長辺綴じ / 短辺綴じ)。端末ごとに管理画面で決めた値を画面が付けてくる
  if (!PRINT_SIDES.includes(sides)) return { ok: false, error: 'invalid_sides' };
  // 用紙に合わせて縮小 (IPP の print-scaling=fit)。端末ごとに管理画面で決めた値。省略は true
  if (typeof fit !== 'boolean') return { ok: false, error: 'invalid_fit' };
  // 送り方。端末ごとに管理画面で決めた値。省略は ipp
  if (!PRINT_PROTOCOLS.includes(protocol)) return { ok: false, error: 'invalid_protocol' };
  return askHost(
    { type: 'print_pdf', printer, pdf_base64: pdf, job_name: jobName, sides, fit, protocol },
    // format は host が送った document-format (0.5.25〜。それより前の host は付けない)
    (m) => m.type === 'print_done' && { ok: true, ...(typeof m.format === 'string' ? { format: m.format } : {}) },
    { timeoutMs: PRINT_TIMEOUT_MS, timeoutError: 'プリンターから答えがありません' },
  );
}

// host は機種名の答えを 10 秒まで待つ
const PRINTER_INFO_TIMEOUT_MS = 15_000;

/** プリンターの機種名と扱える形式を聞く (0.5.27〜)。宛先が違えば host を起動しない。繋がらない・分からないときも ok で model: null・formats: [] */
async function printerInfo(msg, tabId) {
  const printer = printerAddr(msg.printer);
  if (!printer) return { ok: false, error: 'invalid_printer' };
  return askHost(
    { type: 'printer_info', printer },
    (m) =>
      m.type === 'printer_info' && {
        ok: true,
        model: typeof m.model === 'string' ? m.model : null,
        formats: Array.isArray(m.formats) ? m.formats.filter((f) => typeof f === 'string') : [],
      },
    { timeoutMs: PRINTER_INFO_TIMEOUT_MS, timeoutError: 'プリンターの機種名を聞けませんでした (host から答えがありません)', tabId },
  );
}

// ---- 端末の復旧 --------------------------------------------------------------

// host はファームを取るのに最大 60 秒 × 2、端末を探すのに 40 秒、書くのに 30 秒ほどかける
const FLASH_TIMEOUT_MS = 240_000;
const FLASH_TARGETS = ['station-c6'];
/** 書いているか診断している最中 (同時に 2 つ起動すると、同じ端末を取り合う) */
let flashing = false;

/**
 * USB の端末のファームを書き直す (0.5.30〜)。鍵と血圧計の登録は残る。画面が閉じても書き終えるまで待つ (途中で切ると起動しない端末が残る)。
 * 端末が 2 台以上あれば `devices` に USB のシリアル番号を返すので、`serial` で選んで頼み直す
 */
const flashDevice = (msg, onProgress = () => {}) =>
  onDevice(
    'flash_device',
    msg,
    (m) => {
      if (m.type === 'flash_progress') onProgress(m.stage, m.percent);
      if (m.type === 'flash_done') return { ok: true, serial: m.serial };
    },
    { timeoutMs: FLASH_TIMEOUT_MS, timeoutError: '書き込みが終わりませんでした。USB を挿し直して、もう一度やり直してください' },
  );

// host は端末を探して聞くのに 25 秒、公開中の版を取るのに最大 60 秒かける
const DIAG_TIMEOUT_MS = 90_000;

/** USB の端末を 1 回再起動させて状態を聞く (0.5.30〜。パネルからだけ) */
const diagDevice = (msg) =>
  onDevice('diag_device', msg, (m) => m.type === 'diag_done' && { ok: true, serial: m.serial, report: m.report }, {
    timeoutMs: DIAG_TIMEOUT_MS,
    timeoutError: '診断が終わりませんでした。USB を挿し直して、もう一度やり直してください',
  });

/** 端末のポートを使う要求を、同時に 1 つだけ host に頼む。失敗の形はどれも flash_error */
async function onDevice(type, { target, serial = null }, parse, opt) {
  if (!FLASH_TARGETS.includes(target)) return { ok: false, error: 'invalid_target' };
  if (serial !== null && (typeof serial !== 'string' || !/^[0-9A-Fa-f:]{1,40}$/.test(serial))) return { ok: false, error: 'invalid_serial' };
  if (flashing) return { ok: false, error: '書き込みか診断の途中です。終わるまで待ってください' };
  flashing = true;
  try {
    return await askHost(
      { type, target, serial },
      (m) => (m.type === 'flash_error' ? { ok: false, error: m.message, devices: m.devices ?? [] } : parse(m)),
      opt,
    );
  } finally {
    flashing = false;
  }
}

// host は最大 9 秒見る
const FLASH_CHECK_TIMEOUT_MS = 20_000;

/** つながっている端末と、つなぎ直しを繰り返しているか。ポートは開かない (点呼の画面が使っていても見られる) */
const checkDevices = () =>
  askHost(
    { type: 'flash_check' },
    (m) => m.type === 'flash_devices' && { ok: true, devices: m.devices },
    { timeoutMs: FLASH_CHECK_TIMEOUT_MS, timeoutError: 'host から答えがありません' },
  );

// ---- 携帯で点呼 --------------------------------------------------------------

const PHONE_TENKO_STATUS_TIMEOUT_MS = 10_000;

/** この PC で携帯で点呼が使えるか (0.5.28〜) */
const phoneTenkoStatus = (tabId) =>
  askHost(
    { type: 'phone_tenko_status' },
    (m) => m.type === 'phone_tenko_status' && { ok: true, supported: m.supported === true, message: m.message ?? null },
    { timeoutMs: PHONE_TENKO_STATUS_TIMEOUT_MS, timeoutError: 'host から答えがありません', tabId },
  );

// ---- Windows のログ ----------------------------------------------------------

// host は最大 10 秒読む
const WINDOWS_LOG_TIMEOUT_MS = 20_000;
const WINDOWS_LOG_MAX_RANGE_MS = 48 * 3600 * 1000;

/** System ログの USB・電源などの行を新しい順に読む (0.5.33〜)。期間は UTC のミリ秒。形が違えば host を起動しない */
async function readWindowsLog({ from_ms: from, to_ms: to }, tabId) {
  if (!Number.isSafeInteger(from) || !Number.isSafeInteger(to) || from < 0 || from >= to || to - from > WINDOWS_LOG_MAX_RANGE_MS) {
    return { ok: false, error: '期間は UTC のミリ秒の整数で、48 時間までで指定してください' };
  }
  return askHost(
    { type: 'windows_log_read', from_ms: from, to_ms: to },
    (m) => m.type === 'windows_log' && { ok: true, events: m.events, truncated: m.truncated },
    { timeoutMs: WINDOWS_LOG_TIMEOUT_MS, timeoutError: 'host から答えがありません', tabId },
  );
}

// ---- つながっている機械 ------------------------------------------------------

const USB_PORTS_TIMEOUT_MS = 10_000;

/** この PC につながっている COM ポートと USB の機械 (0.5.34〜) */
const usbPorts = (tabId) =>
  askHost(
    { type: 'usb_ports' },
    (m) => m.type === 'usb_ports' && { ok: true, ports: m.ports },
    { timeoutMs: USB_PORTS_TIMEOUT_MS, timeoutError: 'host から答えがありません', tabId },
  );

async function onExternal(msg, sender) {
  // 鍵 (parseTokenMessage が origin も確かめる)
  const t = parseTokenMessage(msg, sender);
  if (t) {
    token = { value: t.token, exp: t.exp };
    refreshConfig().catch((e) => console.error('refreshConfig', e));
    return { ok: true };
  }
  if (!fromPwa(sender)) return { ok: false, error: 'origin' };
  notePwaTab(sender);
  if (msg?.type === 'cam_pointer') {
    const p = parsePointerMessage(msg, sender);
    return p ? { ok: true, via: sendPointer(p.viewerId, p.pointer) } : { ok: false, error: 'pointer' };
  }
  if (msg?.type === 'legacy_alc_read') return readLegacyAlc(msg.dir, sender.tab?.id);
  if (msg?.type === 'legacy_alc_pick') return pickLegacyAlc(msg.dir, sender.tab?.id);
  if (msg?.type === 'print_pdf') return printPdf(msg);
  if (msg?.type === 'printer_info') return printerInfo(msg, sender.tab?.id);
  if (msg?.type === 'flash_device') return flashDevice(msg);
  if (msg?.type === 'phone_tenko_status') return phoneTenkoStatus(sender.tab?.id);
  if (msg?.type === 'windows_log_read') return readWindowsLog(msg, sender.tab?.id);
  if (msg?.type === 'usb_ports') return usbPorts(sender.tab?.id);
  if (msg?.type === 'cam_status') return { ok: true, status: await snapshot() };
  // IDIS の NVR の録画 (0.5.9〜。パネルの欄と同じ idisRequest)。Windows 7 (サイドパネルの無い Chrome) では使わない
  if (msg?.type === 'cam_idis') {
    if (!chrome.sidePanel) return { ok: false, error: 'この PC (Windows 7) では IDIS の録画の取り出しは使えません' };
    return idisRequest(msg);
  }
  if (msg?.type === 'cam_control' && CONTROL_ACTIONS.includes(msg.action)) {
    const r = await control(msg.action);
    return { ...r, status: await snapshot() };
  }
  return { ok: false, error: 'unknown' };
}

// externally_connectable で alc.ippoan.org のページだけが送れる。送り主の origin も確かめる
chrome.runtime.onMessageExternal.addListener((msg, sender, sendResponse) => {
  onExternal(msg, sender)
    .then(sendResponse)
    .catch((e) => sendResponse({ ok: false, error: e.message }));
  return true;
});

chrome.runtime.onConnectExternal.addListener(connectPhoneTenko);

chrome.runtime.onStartup.addListener(resync);
chrome.runtime.onInstalled.addListener(resync);
// 入れた・読み込み直した直後 (サイドパネルの無い Chrome) と Chrome が上がったとき: 6 時間待たずに確認し、host に manifest を合わせさせる。
// 合わせると読み込み直してもう 1 回ここに来るが、次の確認では書き換わらないので続かない
chrome.runtime.onInstalled.addListener((d) => {
  if (!chrome.sidePanel || d?.reason === 'chrome_update') chrome.alarms.create(UPDATE_RETRY_ALARM, { delayInMinutes: 1 });
});
chrome.alarms.onAlarm.addListener((a) => {
  if (a.name === ALARM) resync();
reloadIfUpdatedOnDisk();
  if (a.name === UPDATE_ALARM || a.name === UPDATE_RETRY_ALARM) checkHostUpdate();
});
chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (msg?.type === 'update_check') checkHostUpdate();
  // パネルから。途中経過と結果は storage.session の RECOVER_KEY
  if (msg?.type === 'recover' && sender.id === chrome.runtime.id && !sender.tab) {
    const to = { target: 'station-c6', serial: msg.serial ?? null };
    if (msg.kind === 'flash') recover('flash', (onProgress) => flashDevice(to, onProgress));
    if (msg.kind === 'diag') recover('diag', () => diagDevice(to));
  }
  if (msg?.type === 'recover_check' && sender.id === chrome.runtime.id && !sender.tab) {
    checkDevices()
      .then(sendResponse)
      .catch((e) => sendResponse({ ok: false, error: e.message }));
    return true;
  }
  // パネル (この拡張のページ) からだけ。答えは非同期
  if (msg?.type === 'idis' && sender.id === chrome.runtime.id && !sender.tab) {
    idisRequest(msg)
      .then(sendResponse)
      .catch((e) => sendResponse({ ok: false, error: e.message }));
    return true;
  }
});
idisInit().catch((e) => console.error('idisInit', e));
// local = 担当カメラの写し・「停止」。session (状態・パスワード) は見ない (パスワードは refreshConfig が resync する)
chrome.storage.onChanged.addListener((changes, area) => area === 'local' && resync());

// keepalive で生きている間は何もしない。worker が止まっていたらこの alarm が起こし、下の resync で繋ぎ直す
chrome.alarms.get(ALARM).then((a) => a || chrome.alarms.create(ALARM, { periodInMinutes: 0.5 }));
chrome.alarms
  .get(UPDATE_ALARM)
  .then((a) => a || chrome.alarms.create(UPDATE_ALARM, { delayInMinutes: UPDATE_FIRST_MIN, periodInMinutes: UPDATE_PERIOD_MIN }));
resync();
