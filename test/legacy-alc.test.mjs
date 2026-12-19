// 拡張の旧アルコール検知機の口 ({type:'legacy_alc_read'}) と、worker の起き直しをまたぐ状態の単体テスト。chrome を偽物にして background.js をそのまま読み込む:
//
//   node --test test/legacy-alc.test.mjs      (npm install は要らない)
//
// 偽物は Chrome 109・担当カメラの無い PC の形 (sidePanel が無い)。

import assert from 'node:assert/strict';
import { beforeEach, mock, test } from 'node:test';

const event = () => {
  const fns = [];
  return { addListener: (f) => fns.push(f), emit: (...a) => fns.forEach((f) => f(...a)) };
};
const area = (stored = {}) => ({ get: async () => structuredClone(stored), set: async (v) => void Object.assign(stored, structuredClone(v)), remove: async () => {} });
// 前の worker が書いた状態
const session = { status: { hostVersion: '0.5.19', update: ['最新', 'ok'], updateState: 'latest', updateAt: 5, signal: ['接続済み', 'ok'] } };

let ports = [];
const onMessageExternal = event();
globalThis.chrome = {
  action: { setPopup: async () => {}, setBadgeText: async () => {}, setBadgeBackgroundColor: async () => {} },
  alarms: { get: async () => ({}), create: () => {}, clear: async () => {}, onAlarm: event() },
  storage: { local: area(), session: area(session), onChanged: event() },
  runtime: {
    id: 'test',
    lastError: undefined,
    getManifest: () => ({ version: '0.0.0' }),
    onMessage: event(),
    onMessageExternal,
    onStartup: event(),
    onInstalled: event(),
    connectNative() {
      const port = { sent: [], closed: 0, onMessage: event(), onDisconnect: event() };
      port.postMessage = (m) => port.sent.push(m);
      port.disconnect = () => port.closed++;
      ports.push(port);
      return port;
    },
  },
};
await import('../extension/background.js');

const ORIGIN = 'https://alc.ippoan.org';
const ask = (msg, origin = ORIGIN) => new Promise((resolve) => onMessageExternal.emit(msg, { origin }, resolve));
const tick = () => new Promise((r) => setImmediate(r));

beforeEach(() => {
  ports = [];
  chrome.runtime.lastError = undefined;
});

test('worker が起き直しても host の版と更新の結果は残る', async () => {
  await tick();
  const { hostVersion, update, updateState, updateAt, signal } = session.status;
  assert.deepEqual({ hostVersion, update, updateState, updateAt }, { hostVersion: '0.5.19', update: ['最新', 'ok'], updateState: 'latest', updateAt: 5 });
  // ほかは今の worker の状態
  assert.notDeepEqual(signal, ['接続済み', 'ok']);
});

test('host の答えを返して切る', async () => {
  const answer = ask({ type: 'legacy_alc_read', dir: 'C:\\検知機' });
  await tick();
  const [port] = ports;
  const [{ id, ...sent }] = port.sent;
  assert.deepEqual(sent, { type: 'legacy_alc_read', dir: 'C:\\検知機' });
  const files = [{ folder: 'tdata', date: '20261219', data: 'AAE=' }];
  const skipped = [{ folder: 'tdata_old', date: '20261218', reason: '32KB を超えています' }];
  port.onMessage.emit({ type: 'ready', version: '0.5.18' });
  port.onMessage.emit({ type: 'legacy_alc_files', id: 'ほかの要求', files: [], skipped: [] });
  assert.equal(port.closed, 0);
  port.onMessage.emit({ type: 'legacy_alc_files', id, files, skipped });
  assert.deepEqual(await answer, { ok: true, files, skipped });
  assert.equal(port.closed, 1);
  assert.equal(ports.length, 1);
});

test('host の失敗をそのまま返す', async () => {
  const answer = ask({ type: 'legacy_alc_read', dir: 'C:\\x' });
  await tick();
  ports[0].onMessage.emit({ type: 'legacy_alc_error', id: ports[0].sent[0].id, message: 'ありません' });
  assert.deepEqual(await answer, { ok: false, error: 'ありません' });
  assert.equal(ports[0].closed, 1);
});

test('古い host (log しか返さない) は 10 秒で諦めて更新を促す', async () => {
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    let got;
    const answer = ask({ type: 'legacy_alc_read', dir: 'C:\\x' }).then((r) => (got = r));
    await tick();
    ports[0].onMessage.emit({ type: 'ready', version: '0.5.17' });
    ports[0].onMessage.emit({ type: 'log', message: '読めないメッセージ' });
    mock.timers.tick(9_999);
    await tick();
    assert.equal(got, undefined);
    mock.timers.tick(1);
    await answer;
    assert.equal(got.ok, false);
    assert.match(got.error, /host を更新してください/);
    assert.equal(ports[0].closed, 1);
  } finally {
    mock.timers.reset();
  }
});

test('host が入っていない・落ちた', async () => {
  const answer = ask({ type: 'legacy_alc_read', dir: 'C:\\x' });
  await tick();
  chrome.runtime.lastError = { message: 'Specified native messaging host not found.' };
  ports[0].onDisconnect.emit();
  const r = await answer;
  assert.equal(r.ok, false);
  assert.match(r.error, /not found/);
});

test('dir の形が違えば host を起動しない', async () => {
  for (const dir of [undefined, null, 5, {}, '', '  ', 'a'.repeat(501)]) {
    assert.equal((await ask({ type: 'legacy_alc_read', dir })).ok, false);
  }
  assert.equal(ports.length, 0);
});

test('alc の画面以外からは受けない', async () => {
  assert.deepEqual(await ask({ type: 'legacy_alc_read', dir: 'C:\\x' }, 'https://example.com'), { ok: false, error: 'origin' });
  assert.equal(ports.length, 0);
});
