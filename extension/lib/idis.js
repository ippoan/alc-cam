// IDIS の NVR の録画の一覧と取り出し (0.5.8〜)。background (service worker) が使う。
//
// host をこのためだけに起動し (connectNative。カメラの host とは別のプロセス。config は送らない)、
// idis_list / idis_list_day / idis_fetch / idis_cancel を送る。NVR の接続先・ユーザー名・パスワードは、担当カメラのうち
// NVR のチャンネル (RTSP の path が trackID=N) の RTSP の設定から作って要求に付ける (0.5.10〜。DirectIP は RTSP と同じアカウント。
// nvrFromCameras)。担当に NVR のチャンネルが無ければ付けず、host は自分の idis.json を使う。映像は host がその PC に MP4 で保存し、ここへはパスと途中経過だけが来る
// (native messaging の 1 通 1MB の上限)。形は docs/host-protocol.md の「IDIS の NVR の録画」。
//
// パネルとのやり取り: パネル → chrome.runtime.sendMessage({type:'idis', action, ...}) → idisRequest() の答え。
// 取り出しの途中経過と結果は storage.session の IDIS_KEY に置き、パネルは storage.onChanged で描く
// (パネルを閉じても取り出しは続く。port が開いている間は service worker も止まらない)。

import { HOST_NAME } from './host.js';
import { PASSWORDS_KEY } from './settings.js';

export const IDIS_KEY = 'idis';
/** 一覧の答えを待つ上限 (NVR に繋がらないときは host が 5 秒で諦めるが、念のため) */
const REPLY_TIMEOUT_MS = 60_000;
/** 用が済んだ host を切るまで */
const IDLE_MS = 60_000;

let port = null;
let idleTimer = null;
let seq = 0;
/** 一覧の要求 id → resolve */
const waiting = new Map();
/** 取り出し 1 件 ({id, cam, from, to, state: running|done|error, ...})。同時に 1 件だけ */
let job = null;

/** RTSP の path → NVR のチャンネル番号 (trackID=N。1 始まり)。NVR のチャンネルでなければ 0 */
export function trackId(path) {
  const m = /(?:^|[/?&])trackID=(\d{1,2})(?:$|[&/])/i.exec(String(path ?? ''));
  return m ? Number(m[1]) : 0;
}

/**
 * 担当カメラ (storage.local の cameras) とパスワード (storage.session) から、NVR の接続先と CH ごとの名前を作る。
 * NVR のチャンネル (trackID=N) が最も多い host を選ぶ。無い・パスワード待ちなら null
 * @returns {{nvr: {host: string, user: string, password: string}, names: string[]} | null}
 */
export function nvrFromCameras(cameras, passwords) {
  const byHost = new Map();
  for (const c of cameras ?? []) {
    const n = trackId(c?.rtsp?.path);
    if (!n || !c.rtsp.host) continue;
    const list = byHost.get(c.rtsp.host) ?? [];
    list.push({ n, cam: c });
    byHost.set(c.rtsp.host, list);
  }
  const [host, list] = [...byHost].sort((a, b) => b[1].length - a[1].length)[0] ?? [];
  const withPassword = list?.find(({ cam }) => passwords?.[cam.id]);
  if (!withPassword) return null;
  const names = [];
  for (const { n, cam } of list) if (n <= 8) names[n - 1] = String(cam.name ?? '');
  return {
    nvr: { host, user: withPassword.cam.rtsp.username ?? '', password: passwords[withPassword.cam.id] },
    names: Array.from({ length: 8 }, (_, i) => names[i] ?? ''),
  };
}

/** 今の担当カメラから NVR の接続先を (あれば) 要求に付ける */
async function withNvr(msg) {
  const { cameras } = await chrome.storage.local.get('cameras');
  const passwords = (await chrome.storage.session.get(PASSWORDS_KEY))[PASSWORDS_KEY];
  const found = nvrFromCameras(cameras, passwords);
  return found ? { ...msg, ...found } : msg;
}

function nextId(kind) {
  seq += 1;
  return `${kind}-${Date.now().toString(36)}-${seq}`;
}

async function setJob(patch) {
  job = patch && { ...job, ...patch, at: Date.now() };
  await chrome.storage.session.set({ [IDIS_KEY]: job });
}

function busy() {
  return waiting.size > 0 || job?.state === 'running';
}

function scheduleIdle() {
  clearTimeout(idleTimer);
  idleTimer = busy() ? null : setTimeout(close, IDLE_MS);
}

function close() {
  clearTimeout(idleTimer);
  idleTimer = null;
  const p = port;
  port = null;
  p?.disconnect();
}

function onMessage(m) {
  switch (m.type) {
    case 'idis_days':
    case 'idis_hours':
      waiting.get(m.id)?.(m);
      break;
    case 'idis_progress':
      if (job?.id === m.id) setJob({ time: m.time, frames: m.frames, bytes: m.bytes });
      break;
    case 'idis_done':
      if (job?.id === m.id) setJob({ ...m, type: undefined, state: 'done' });
      break;
    case 'idis_error':
      if (waiting.has(m.id)) waiting.get(m.id)(m);
      else if (job?.id === m.id) setJob({ state: 'error', message: m.message });
      break;
    case 'log':
      console.log('[host idis]', m.message);
      break;
  }
  scheduleIdle();
}

function ensurePort() {
  if (port) return port;
  const p = chrome.runtime.connectNative(HOST_NAME);
  p.onMessage.addListener(onMessage);
  p.onDisconnect.addListener(() => {
    const reason = chrome.runtime.lastError?.message ?? 'host が終了しました';
    if (port !== p) return;
    port = null;
    for (const [id, resolve] of waiting) resolve({ type: 'idis_error', id, message: reason });
    if (job?.state === 'running') setJob({ state: 'error', message: `host が止まりました: ${reason}` });
  });
  port = p;
  return p;
}

/** 一覧の要求を送って答え (idis_days / idis_hours / idis_error) を待つ */
async function ask(plain) {
  const msg = await withNvr(plain);
  const id = nextId(msg.type);
  return new Promise((resolve) => {
    const timer = setTimeout(() => done({ type: 'idis_error', id, message: '答えが来ません (host か NVR が応答しない)' }), REPLY_TIMEOUT_MS);
    function done(m) {
      clearTimeout(timer);
      waiting.delete(id);
      scheduleIdle();
      resolve(m);
    }
    waiting.set(id, done);
    clearTimeout(idleTimer);
    ensurePort().postMessage({ ...msg, id });
  });
}

/** service worker が起き直したとき: 前の worker の取り出しは port ごと止まっている (host も終わった) */
export async function idisInit() {
  const prev = (await chrome.storage.session.get(IDIS_KEY))[IDIS_KEY];
  if (prev?.state === 'running' && !job) {
    job = prev;
    await setJob({ state: 'error', message: '拡張の service worker が止まったため中断しました。もう一度取り出してください' });
  }
}

/** 'YYYY-MM-DDTHH:MM[:SS]' (datetime-local) か 'YYYY-MM-DD HH:MM:SS' なら true */
export function isTime(s) {
  return typeof s === 'string' && /^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2})?$/.test(s);
}

/**
 * パネルからの {type:'idis', action, ...}。
 *   list → {ok, cameras, days}   list_day {date} → {ok, date, cameras, hours}
 *   fetch {cam, from, to} → {ok, id}   cancel → {ok}   status → {ok, job}
 */
export async function idisRequest(msg) {
  switch (msg?.action) {
    case 'list': {
      const r = await ask({ type: 'idis_list' });
      return r.type === 'idis_days' ? { ok: true, cameras: r.cameras, days: r.days } : { ok: false, error: r.message };
    }
    case 'list_day': {
      if (!/^\d{4}-\d{2}-\d{2}$/.test(msg.date ?? '')) return { ok: false, error: '日付が不正です' };
      const r = await ask({ type: 'idis_list_day', date: msg.date });
      return r.type === 'idis_hours' ? { ok: true, date: r.date, cameras: r.cameras, hours: r.hours } : { ok: false, error: r.message };
    }
    case 'fetch': {
      if (job?.state === 'running') return { ok: false, error: '取り出し中です (終わるか中止してから)' };
      const cam = Number(msg.cam);
      if (!Number.isInteger(cam) || cam < 0 || cam > 7) return { ok: false, error: 'カメラが不正です' };
      if (!isTime(msg.from) || !isTime(msg.to)) return { ok: false, error: '開始・終了の日時が不正です' };
      if (msg.to.replace('T', ' ') <= msg.from.replace('T', ' ')) return { ok: false, error: '終了は開始より後にしてください' };
      const id = nextId('fetch');
      job = null;
      await setJob({ id, cam, from: msg.from, to: msg.to, state: 'running', frames: 0, bytes: 0 });
      clearTimeout(idleTimer);
      ensurePort().postMessage(await withNvr({ type: 'idis_fetch', id, cam, from: msg.from, to: msg.to }));
      return { ok: true, id };
    }
    case 'cancel':
      if (job?.state === 'running') port?.postMessage({ type: 'idis_cancel', id: job.id });
      return { ok: true };
    case 'status':
      return { ok: true, job };
    default:
      return { ok: false, error: 'unknown' };
  }
}
