// 携帯で点呼の口 (extension/lib/phone-tenko.js の port と {type:'phone_tenko_status'}) の単体テスト。chrome を偽物にして background.js を読み込む:
//
//   node --test test/phone-tenko.test.mjs      (npm install は要らない)

import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';

const event = () => {
  const fns = new Set();
  return { addListener: (f) => fns.add(f), removeListener: (f) => fns.delete(f), emit: (...a) => [...fns].forEach((f) => f(...a)) };
};
const area = () => ({ get: async () => ({}), set: async () => {}, remove: async () => {} });
const newPort = (extra = {}) => {
  const port = { sent: [], closed: 0, onMessage: event(), onDisconnect: event(), ...extra };
  port.postMessage = (m) => {
    // 切った port へ送ると Chrome は例外を投げる
    if (port.closed) throw new Error('Attempting to use a disconnected port object');
    port.sent.push(m);
  };
  port.disconnect = () => port.closed++;
  return port;
};

let hosts = [];
Object.defineProperty(globalThis, 'navigator', { value: { userAgent: 'Mozilla/5.0 (Windows NT 10.0) Chrome/140.0.0.0 Safari/537.36' }, configurable: true });
globalThis.fetch = async () => ({ json: async () => ({ version: '0.0.0' }) });
const onMessageExternal = event();
const onConnectExternal = event();
globalThis.chrome = {
  action: { setPopup: async () => {}, setBadgeText: async () => {}, setBadgeBackgroundColor: async () => {} },
  alarms: { get: async () => ({}), create: () => {}, clear: async () => {}, onAlarm: event() },
  storage: { local: area(), session: area(), onChanged: event() },
  tabs: { onRemoved: event() },
  runtime: {
    id: 'test',
    lastError: undefined,
    getManifest: () => ({ version: '0.0.0' }),
    getURL: (p) => p,
    reload: () => {},
    onMessage: event(),
    onMessageExternal,
    onConnectExternal,
    onStartup: event(),
    onInstalled: event(),
    connectNative() {
      const port = newPort();
      hosts.push(port);
      return port;
    },
  },
};
await import('../extension/background.js');

const ORIGIN = 'https://alc.ippoan.org';
const V = '0011223344556677';
const connect = (name = 'phone-tenko', origin = ORIGIN) => {
  const page = newPort({ name, sender: { origin, tab: { id: 7 } } });
  onConnectExternal.emit(page);
  return { page, host: hosts[0] };
};
const ask = (msg, origin = ORIGIN) => new Promise((resolve) => onMessageExternal.emit(msg, { origin, tab: { id: 7 } }, resolve));
const tick = () => new Promise((r) => setImmediate(r));

beforeEach(() => {
  hosts = [];
  chrome.runtime.lastError = undefined;
});

test('origin か port の名前が違えば、切って host を起動しない', () => {
  for (const [name, origin] of [
    ['phone-tenko', 'https://example.com'],
    ['phone-tenko', 'http://alc.ippoan.org'],
    ['phone-tenko', 'https://alc.ippoan.org.example.com'],
    ['phone-tenko', undefined],
    ['ほか', ORIGIN],
  ]) {
    // 既定値に落ちないよう undefined はここで組む
    const page = newPort({ name, sender: { origin } });
    onConnectExternal.emit(page);
    assert.equal(page.closed, 1, `${name} ${origin}`);
    assert.deepEqual(page.sent, []);
  }
  assert.equal(hosts.length, 0);
});

test('beacon を host へ、heard と state だけを画面へ渡す', () => {
  const { page, host } = connect();
  page.onMessage.emit({ type: 'beacon', value: V, until_ms: 1800000000000.7, ほか: 1 });
  page.onMessage.emit({ type: 'print_pdf', printer: '192.168.1.20' });
  assert.deepEqual(host.sent, [{ type: 'beacon', value: V, until_ms: 1800000000000 }]);
  const state = { type: 'state', on: true, message: null };
  const heard = { type: 'heard', answers: [{ value: V, prev_value: null, status: 194, nonce: '01020304', mac: 'ab'.repeat(12), count: 3, rssi: -50, last_ms: 5 }] };
  for (const m of [{ type: 'ready', version: '0.5.28' }, state, { type: 'log', message: 'x' }, heard]) host.onMessage.emit(m);
  assert.deepEqual(page.sent, [state, heard]);
  assert.equal(host.closed, 0);
});

test('beacon の形が違えば host へ渡さず、今の on のまま知らせる', () => {
  const { page, host } = connect();
  host.onMessage.emit({ type: 'state', on: true, message: null });
  page.sent.length = 0;
  const bad = [{}, { value: V }, { value: 'zz', until_ms: 5 }, { value: `${V}0`, until_ms: 5 }, { value: V, until_ms: '5' }, { value: V, until_ms: NaN }, { value: V, until_ms: -1 }];
  for (const m of bad) page.onMessage.emit({ type: 'beacon', ...m });
  assert.deepEqual(host.sent, []);
  assert.equal(page.sent.length, bad.length);
  assert.deepEqual(page.sent[0], { type: 'state', on: true, message: 'ビーコンの値の形が違います' });
});

test('画面が閉じたら host を切る', () => {
  const { page, host } = connect();
  page.closed = 1;
  page.onDisconnect.emit();
  assert.equal(host.closed, 1);
  // 切る前に host が書いた分が届いても、閉じた画面へは送らない
  host.onMessage.emit({ type: 'heard', answers: [] });
  assert.deepEqual(page.sent, []);
});

test('host が終わったら、理由を伝えて画面の port を切る', () => {
  const { page, host } = connect();
  host.onMessage.emit({ type: 'state', on: true, message: null });
  chrome.runtime.lastError = { message: 'Specified native messaging host not found.' };
  host.onDisconnect.emit();
  assert.deepEqual(page.sent.at(-1), { type: 'state', on: false, message: 'host に繋がりません: Specified native messaging host not found.' });
  assert.equal(page.closed, 1);
});

test('beacon を知らない古い host には更新を促して切る', () => {
  const { page, host } = connect();
  host.onMessage.emit({ type: 'log', message: '読めないメッセージ: unknown variant `beacon`' });
  assert.deepEqual(page.sent, [{ type: 'state', on: false, message: 'host が古いので使えません。host を更新してください' }]);
  assert.deepEqual([page.closed, host.closed], [1, 1]);
});

test('画面ごとに別の host を動かす', () => {
  const a = connect();
  connect();
  assert.equal(hosts.length, 2);
  a.page.onDisconnect.emit();
  assert.deepEqual(hosts.map((h) => h.closed), [1, 0]);
});

test('phone_tenko_status: host に 1 回聞いて返す', async () => {
  for (const [supported, message] of [[true, null], [false, 'この PC の host では使えません']]) {
    hosts = [];
    const answer = ask({ type: 'phone_tenko_status' });
    await tick();
    const [{ id, ...sent }] = hosts[0].sent;
    assert.deepEqual(sent, { type: 'phone_tenko_status' });
    hosts[0].onMessage.emit({ type: 'phone_tenko_status', id, supported, message });
    assert.deepEqual(await answer, { ok: true, supported, message });
    assert.equal(hosts[0].closed, 1);
  }
});

test('phone_tenko_status: 古い host・alc の画面以外', async () => {
  const answer = ask({ type: 'phone_tenko_status' });
  await tick();
  hosts[0].onMessage.emit({ type: 'log', message: '読めないメッセージ: unknown variant `phone_tenko_status`' });
  assert.deepEqual(await answer, { ok: false, error: 'host が古いので使えません。host を更新してください' });
  hosts = [];
  assert.deepEqual(await ask({ type: 'phone_tenko_status' }, 'https://example.com'), { ok: false, error: 'origin' });
  assert.equal(hosts.length, 0);
});
