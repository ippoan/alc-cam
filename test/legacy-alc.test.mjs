// 拡張の旧アルコール検知機の口 ({type:'legacy_alc_read'}・{type:'legacy_alc_pick'})・印刷の口 ({type:'print_pdf'}・{type:'printer_info'})・端末の復旧の口 ({type:'flash_device'})・Windows のログの口 ({type:'windows_log_read'})・つながっている機械の口 ({type:'usb_ports'}) と、worker の起き直しをまたぐ状態・更新の後の読み込み直しの単体テスト。chrome を偽物にして background.js をそのまま読み込む:
//
//   node --test test/legacy-alc.test.mjs      (npm install は要らない)
//
// 偽物は Chrome 109・担当カメラの無い PC の形 (sidePanel が無い)。

import assert from 'node:assert/strict';
import { beforeEach, mock, test } from 'node:test';

const event = () => {
  const fns = new Set();
  return { addListener: (f) => fns.add(f), removeListener: (f) => fns.delete(f), emit: (...a) => [...fns].forEach((f) => f(...a)), count: () => fns.size };
};
const area = (stored = {}) => ({ get: async () => structuredClone(stored), set: async (v) => void Object.assign(stored, structuredClone(v)), remove: async () => {} });
// 前の worker が書いた状態
const session = { status: { hostVersion: '0.5.19', update: ['最新', 'ok'], updateState: 'latest', updateAt: 5, signal: ['接続済み', 'ok'] } };

let ports = [];
let reloads = 0;
/** 別のページに替えたタブ [番号, URL] */
let moved = [];
const alarms = [];
Object.defineProperty(globalThis, 'navigator', { value: { userAgent: 'Mozilla/5.0 (Windows NT 6.1) Chrome/109.0.0.0 Safari/537.36' }, configurable: true });
// ディスクの manifest.json (版は動いている物と同じ)
globalThis.fetch = async () => ({ json: async () => ({ version: '0.0.0' }) });
const onMessageExternal = event();
globalThis.chrome = {
  action: { setPopup: async () => {}, setBadgeText: async () => {}, setBadgeBackgroundColor: async () => {} },
  alarms: { get: async () => ({}), create: (name, opt) => alarms.push([name, opt]), clear: async () => {}, onAlarm: event() },
  storage: { local: area(), session: area(session), onChanged: event() },
  tabs: { onRemoved: event(), update: async (id, { url }) => { if (id === 9) throw new Error('No tab with id: 9'); moved.push([id, url]); } },
  runtime: {
    id: 'test',
    lastError: undefined,
    getManifest: () => ({ version: '0.0.0' }),
    getURL: (p) => p,
    reload: () => reloads++,
    onMessage: event(),
    onMessageExternal,
    onConnectExternal: event(),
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
const ask = (msg, origin = ORIGIN) => new Promise((resolve) => onMessageExternal.emit(msg, { origin, tab: { id: 7 } }, resolve));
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

test('更新の確認に Chrome の版を付け、host が書き換えたときだけ 1 回読み込み直す', async () => {
  const check = async (update) => {
    ports = [];
    chrome.runtime.onMessage.emit({ type: 'update_check' }, {}, () => {});
    assert.deepEqual(ports[0].sent, [{ type: 'update_check', chrome: 109 }]);
    ports[0].onMessage.emit({ type: 'update', current: '0.5.21', message: '', ...update });
    await tick();
    await tick();
  };
  // 版は同じまま manifest を書き換えた
  await check({ state: 'installed', extension_installed: true });
  assert.equal(reloads, 1);
  // 次の確認では host が書き換えない → 読み込み直さない。30 秒ごとの alarm でも同じ
  await check({ state: 'latest', extension_installed: false });
  chrome.alarms.onAlarm.emit({ name: 'alc-cam-watchdog' });
  await tick();
  await tick();
  assert.equal(reloads, 1);
});

test('入れた直後と Chrome が上がったときは、1 分後に確認する', () => {
  const retry = () => alarms.filter(([name]) => name === 'alc-cam-host-update-retry').length;
  const before = retry();
  chrome.runtime.onInstalled.emit({ reason: 'update' });
  assert.equal(retry(), before + 1);
  // サイドパネルのある Chrome では、Chrome が上がったときだけ
  chrome.sidePanel = {};
  try {
    chrome.runtime.onInstalled.emit({ reason: 'update' });
    assert.equal(retry(), before + 1);
    chrome.runtime.onInstalled.emit({ reason: 'chrome_update' });
    assert.equal(retry(), before + 2);
  } finally {
    delete chrome.sidePanel;
  }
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

test('古い host (要求を知らず log を返す) には、待たずに更新を促す', async () => {
  for (const type of ['legacy_alc_read', 'legacy_alc_pick']) {
    ports = [];
    const answer = ask({ type, dir: 'C:\\x' });
    await tick();
    ports[0].onMessage.emit({ type: 'ready', version: '0.5.17' });
    ports[0].onMessage.emit({ type: 'log', message: '読めないメッセージ: unknown variant' });
    const r = await answer;
    assert.equal(r.ok, false);
    assert.match(r.error, /host を更新してください/);
    assert.equal(ports[0].closed, 1);
  }
  assert.equal(session.status.hostVersion, '0.5.17');
});

test('読む答えが 10 秒来なければ諦める', async () => {
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    let got;
    const answer = ask({ type: 'legacy_alc_read', dir: 'C:\\x' }).then((r) => (got = r));
    await tick();
    ports[0].onMessage.emit({ type: 'ready', version: '0.5.20' });
    mock.timers.tick(9_999);
    await tick();
    assert.equal(got, undefined);
    mock.timers.tick(1);
    await answer;
    assert.equal(got.ok, false);
    assert.match(got.error, /共有フォルダ/);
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

test('フォルダを選ぶ窓: 選んだ場所・取り消しを返す', async () => {
  for (const [sent, dir] of [['C:\\x', '\\\\server\\share\\x'], ['', null], [undefined, null]]) {
    ports = [];
    const answer = ask({ type: 'legacy_alc_pick', dir: sent });
    await tick();
    const [port] = ports;
    const [{ id, ...msg }] = port.sent;
    assert.deepEqual(msg, { type: 'legacy_alc_pick', dir: sent ?? '' });
    port.onMessage.emit({ type: 'legacy_alc_picked', id, dir });
    assert.deepEqual(await answer, { ok: true, dir });
    assert.equal(port.closed, 1);
  }
  assert.equal(chrome.tabs.onRemoved.count(), 0);
});

test('フォルダを選ぶ窓: host の時間切れ (4 分半) より長く、worker が止められる 5 分より短く待つ', async () => {
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    let got;
    const answer = ask({ type: 'legacy_alc_pick', dir: '' }).then((r) => (got = r));
    await tick();
    mock.timers.tick(270_000 + 5_000);
    await tick();
    assert.equal(got, undefined);
    mock.timers.tick(15_000);
    await answer;
    assert.equal(got.ok, false);
    assert.equal(ports[0].closed, 1);
  } finally {
    mock.timers.reset();
  }
});

test('フォルダを選ぶ窓: 頼んだ画面のタブが閉じたら host を切る', async () => {
  const answer = ask({ type: 'legacy_alc_pick', dir: '' });
  await tick();
  chrome.tabs.onRemoved.emit(8);
  assert.equal(ports[0].closed, 0);
  chrome.tabs.onRemoved.emit(7);
  assert.equal((await answer).ok, false);
  assert.equal(ports[0].closed, 1);
});

test('フォルダを選ぶ窓: dir の形が違えば host を起動しない', async () => {
  for (const dir of [null, 5, {}, 'a'.repeat(501)]) assert.equal((await ask({ type: 'legacy_alc_pick', dir })).ok, false);
  assert.equal(ports.length, 0);
});

test('alc の画面以外からは受けない', async () => {
  assert.deepEqual(await ask({ type: 'legacy_alc_pick', dir: '' }, 'https://example.com'), { ok: false, error: 'origin' });
  assert.deepEqual(await ask({ type: 'legacy_alc_read', dir: 'C:\\x' }, 'https://example.com'), { ok: false, error: 'origin' });
  assert.equal(ports.length, 0);
});

// ---- Windows のログ ({type:'windows_log_read'}) ----

const LOG = { type: 'windows_log_read', from_ms: 1_798_538_400_000, to_ms: 1_798_542_000_000 };

test('Windows のログ: 期間だけを host へ渡し、答えを返して切る', async () => {
  // 種類やログの名前を付けても host へは渡らない
  const answer = ask({ ...LOG, channel: 'Security' });
  await tick();
  const [port] = ports;
  const [{ id, ...sent }] = port.sent;
  assert.deepEqual(sent, LOG);
  const events = [{ at_ms: 1_798_541_761_000, provider: 'EventLog', event_id: 6008, level: 2, message: 'x' }];
  port.onMessage.emit({ type: 'windows_log', id: 'ほかの要求', events: [], truncated: false });
  assert.equal(port.closed, 0);
  port.onMessage.emit({ type: 'windows_log', id, events, truncated: true });
  assert.deepEqual(await answer, { ok: true, events, truncated: true });
  assert.equal(port.closed, 1);
});

test('Windows のログ: host の失敗・古い host', async () => {
  let answer = ask(LOG);
  await tick();
  ports[0].onMessage.emit({ type: 'windows_log_error', id: ports[0].sent[0].id, message: '開けません' });
  assert.deepEqual(await answer, { ok: false, error: '開けません' });
  assert.equal(ports[0].closed, 1);
  answer = ask(LOG);
  await tick();
  ports[1].onMessage.emit({ type: 'log', message: '読めないメッセージ: unknown variant' });
  assert.match((await answer).error, /host を更新してください/);
  assert.equal(ports[1].closed, 1);
});

test('Windows のログ: 20 秒答えが無ければ諦める', async () => {
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    let got;
    const answer = ask(LOG).then((r) => (got = r));
    await tick();
    mock.timers.tick(19_999);
    await tick();
    assert.equal(got, undefined);
    mock.timers.tick(1);
    await answer;
    assert.equal(got.ok, false);
    assert.equal(ports[0].closed, 1);
  } finally {
    mock.timers.reset();
  }
});

test('Windows のログ: 期間の形が違う・alc の画面以外なら host を起動しない', async () => {
  const from = LOG.from_ms;
  for (const [from_ms, to_ms] of [[undefined, undefined], [from, from], [from, from - 1], [-1, 1], [from + 0.5, from + 2], [String(from), from + 1], [from, from + 48 * 3600 * 1000 + 1], [0, Infinity]]) {
    assert.equal((await ask({ type: 'windows_log_read', from_ms, to_ms })).ok, false);
  }
  assert.deepEqual(await ask(LOG, 'https://example.com'), { ok: false, error: 'origin' });
  assert.equal(ports.length, 0);
});

// ---- つながっている機械 ({type:'usb_ports'}) ----

test('つながっている機械: 答えを返して切る', async () => {
  const answer = ask({ type: 'usb_ports', port: 'COM5' });
  await tick();
  const [port] = ports;
  const [{ id, ...sent }] = port.sent;
  assert.deepEqual(sent, { type: 'usb_ports' });
  const list = [{ port: 'COM5', vid: '303A', pid: '1001', interface: '00', name: 'USB Serial Device (COM5)', problem: 0 }];
  port.onMessage.emit({ type: 'usb_ports', id: 'ほかの要求', ports: [] });
  assert.equal(port.closed, 0);
  port.onMessage.emit({ type: 'usb_ports', id, ports: list });
  assert.deepEqual(await answer, { ok: true, ports: list });
  assert.equal(port.closed, 1);
});

test('つながっている機械: host の失敗・古い host', async () => {
  let answer = ask({ type: 'usb_ports' });
  await tick();
  ports[0].onMessage.emit({ type: 'usb_ports_error', id: ports[0].sent[0].id, message: '調べられません' });
  assert.deepEqual(await answer, { ok: false, error: '調べられません' });
  assert.equal(ports[0].closed, 1);
  answer = ask({ type: 'usb_ports' });
  await tick();
  ports[1].onMessage.emit({ type: 'log', message: '読めないメッセージ: unknown variant' });
  assert.match((await answer).error, /host を更新してください/);
  assert.equal(ports[1].closed, 1);
});

test('つながっている機械: 10 秒答えが無ければ諦める', async () => {
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    let got;
    const answer = ask({ type: 'usb_ports' }).then((r) => (got = r));
    await tick();
    mock.timers.tick(9_999);
    await tick();
    assert.equal(got, undefined);
    mock.timers.tick(1);
    await answer;
    assert.equal(got.ok, false);
    assert.equal(ports[0].closed, 1);
  } finally {
    mock.timers.reset();
  }
});

test('つながっている機械: alc の画面以外なら host を起動しない', async () => {
  assert.deepEqual(await ask({ type: 'usb_ports' }, 'https://example.com'), { ok: false, error: 'origin' });
  assert.equal(ports.length, 0);
});

// ---- 印刷 ({type:'print_pdf'}) ----

const PDF = 'JVBERi0xLjQK';

test('印刷: 宛先を 631 付きにして host に 1 通送り、受けたら切る', async () => {
  const answer = ask({ type: 'print_pdf', printer: '192.168.1.20', pdf_base64: PDF, job_name: '日報 1234' });
  await tick();
  const [port] = ports;
  const [{ id, ...sent }] = port.sent;
  assert.deepEqual(sent, { type: 'print_pdf', printer: '192.168.1.20:631', pdf_base64: PDF, job_name: '日報 1234', sides: 'one-sided', fit: true, protocol: 'ipp' });
  port.onMessage.emit({ type: 'ready', version: '0.5.22' });
  port.onMessage.emit({ type: 'print_done', id: 'ほかの要求' });
  assert.equal(port.closed, 0);
  port.onMessage.emit({ type: 'print_done', id });
  assert.deepEqual(await answer, { ok: true });
  assert.equal(port.closed, 1);
  assert.equal(ports.length, 1);
});

test('印刷: host が print_done に付けた format (0.5.25〜) をそのまま画面へ返す', async () => {
  const answer = ask({ type: 'print_pdf', printer: '192.168.1.20', pdf_base64: PDF });
  await tick();
  ports[0].onMessage.emit({ type: 'print_done', id: ports[0].sent[0].id, format: 'application/pdf' });
  assert.deepEqual(await answer, { ok: true, format: 'application/pdf' });
});

test('印刷: プリンターの失敗をそのまま返す・画面が閉じても待つ', async () => {
  const answer = ask({ type: 'print_pdf', printer: '10.0.0.5:631', pdf_base64: PDF });
  await tick();
  assert.equal(ports[0].sent[0].job_name, '');
  assert.equal(ports[0].sent[0].sides, 'one-sided');
  assert.equal(ports[0].sent[0].fit, true);
  chrome.tabs.onRemoved.emit(7);
  assert.equal(ports[0].closed, 0);
  ports[0].onMessage.emit({ type: 'print_error', id: ports[0].sent[0].id, message: 'プリンターが断りました (IPP status 0x0400)' });
  assert.deepEqual(await answer, { ok: false, error: 'プリンターが断りました (IPP status 0x0400)' });
  assert.equal(ports[0].closed, 1);
});

test('印刷: sides の 3 値はそのまま host へ渡し、それ以外は host を起動せず invalid_sides', async () => {
  for (const sides of ['one-sided', 'two-sided-long-edge', 'two-sided-short-edge']) {
    ports = [];
    const answer = ask({ type: 'print_pdf', printer: '192.168.1.20', pdf_base64: PDF, sides });
    await tick();
    assert.equal(ports[0].sent[0].sides, sides);
    ports[0].onMessage.emit({ type: 'print_done', id: ports[0].sent[0].id });
    assert.deepEqual(await answer, { ok: true });
  }
  ports = [];
  for (const sides of [true, 'duplex', 'two-sided', 'ONE-SIDED', '', null, 1, {}]) {
    assert.deepEqual(await ask({ type: 'print_pdf', printer: '192.168.1.20', pdf_base64: PDF, sides }), { ok: false, error: 'invalid_sides' });
  }
  assert.equal(ports.length, 0);
});

test('印刷: fit の true/false はそのまま・省略は true で host へ渡し、boolean 以外は host を起動せず invalid_fit', async () => {
  for (const [fit, want] of [[true, true], [false, false], [undefined, true]]) {
    ports = [];
    const msg = { type: 'print_pdf', printer: '192.168.1.20', pdf_base64: PDF };
    if (fit !== undefined) msg.fit = fit;
    const answer = ask(msg);
    await tick();
    assert.equal(ports[0].sent[0].fit, want);
    ports[0].onMessage.emit({ type: 'print_done', id: ports[0].sent[0].id });
    assert.deepEqual(await answer, { ok: true });
  }
  ports = [];
  for (const fit of ['true', 'fit', 1, 0, null, {}, []]) {
    assert.deepEqual(await ask({ type: 'print_pdf', printer: '192.168.1.20', pdf_base64: PDF, fit }), { ok: false, error: 'invalid_fit' });
  }
  assert.equal(ports.length, 0);
});

test('印刷: protocol の ipp/lpr はそのまま・省略は ipp で host へ渡し、それ以外は host を起動せず invalid_protocol', async () => {
  for (const [protocol, want] of [['ipp', 'ipp'], ['lpr', 'lpr'], [undefined, 'ipp']]) {
    ports = [];
    const msg = { type: 'print_pdf', printer: '192.168.1.20:631', pdf_base64: PDF };
    if (protocol !== undefined) msg.protocol = protocol;
    const answer = ask(msg);
    await tick();
    assert.equal(ports[0].sent[0].protocol, want);
    // LPR でも宛先は 631 の正規形のまま渡す (host が同じ IP の 515 へ送る)
    assert.equal(ports[0].sent[0].printer, '192.168.1.20:631');
    ports[0].onMessage.emit({ type: 'print_done', id: ports[0].sent[0].id, format: want === 'lpr' ? 'LPR (application/pdf)' : 'application/pdf' });
    assert.deepEqual(await answer, { ok: true, format: want === 'lpr' ? 'LPR (application/pdf)' : 'application/pdf' });
  }
  ports = [];
  for (const protocol of ['LPR', 'raw', 'ipps', '', null, 1, true, {}]) {
    assert.deepEqual(await ask({ type: 'print_pdf', printer: '192.168.1.20', pdf_base64: PDF, protocol }), { ok: false, error: 'invalid_protocol' });
  }
  assert.equal(ports.length, 0);
});

test('印刷: 答えが 120 秒来なければ諦める', async () => {
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    let got;
    const answer = ask({ type: 'print_pdf', printer: '192.168.1.20', pdf_base64: PDF }).then((r) => (got = r));
    await tick();
    mock.timers.tick(119_999);
    await tick();
    assert.equal(got, undefined);
    mock.timers.tick(1);
    await answer;
    assert.equal(got.ok, false);
    assert.equal(ports[0].closed, 1);
  } finally {
    mock.timers.reset();
  }
});

test('印刷: 宛先が違えば host を起動せず invalid_printer', async () => {
  for (const printer of [undefined, '', 'printer.local', '8.8.8.8', '192.0.2.10:631', '192.168.1.20:9100', '172.32.0.1']) {
    assert.deepEqual(await ask({ type: 'print_pdf', printer, pdf_base64: PDF }), { ok: false, error: 'invalid_printer' });
  }
  assert.equal(ports.length, 0);
});

test('印刷: PDF・job_name の形が違えば host を起動しない', async () => {
  for (const pdf_base64 of [undefined, '', 5]) {
    assert.deepEqual(await ask({ type: 'print_pdf', printer: '192.168.1.20', pdf_base64 }), { ok: false, error: 'invalid_pdf' });
  }
  for (const job_name of [5, 'a'.repeat(201)]) {
    assert.deepEqual(await ask({ type: 'print_pdf', printer: '192.168.1.20', pdf_base64: PDF, job_name }), { ok: false, error: 'invalid_job_name' });
  }
  assert.equal(ports.length, 0);
});

test('印刷: alc の画面以外からは受けない', async () => {
  assert.deepEqual(await ask({ type: 'print_pdf', printer: '192.168.1.20', pdf_base64: PDF }, 'https://example.com'), { ok: false, error: 'origin' });
  assert.equal(ports.length, 0);
});

// ---- プリンターの機種名 ({type:'printer_info'}、0.5.27〜) ----

test('機種名: 宛先を 631 付きにして host に 1 通送り、機種名と形式を返して切る', async () => {
  const answer = ask({ type: 'printer_info', printer: '192.168.1.20' });
  await tick();
  const [port] = ports;
  const [{ id, ...sent }] = port.sent;
  assert.deepEqual(sent, { type: 'printer_info', printer: '192.168.1.20:631' });
  port.onMessage.emit({ type: 'printer_info', id: 'ほかの要求', model: 'x', formats: [] });
  assert.equal(port.closed, 0);
  port.onMessage.emit({ type: 'printer_info', id, model: 'Canon iR-ADV C3530', formats: ['application/octet-stream', 'application/pdf'] });
  assert.deepEqual(await answer, { ok: true, model: 'Canon iR-ADV C3530', formats: ['application/octet-stream', 'application/pdf'] });
  assert.equal(port.closed, 1);
  assert.equal(ports.length, 1);
});

test('機種名: 分からない (null・空) はそのまま ok で返し、崩れた値は null・空にする', async () => {
  for (const [model, formats, want] of [
    [null, [], { ok: true, model: null, formats: [] }],
    [undefined, undefined, { ok: true, model: null, formats: [] }],
    [5, 'application/pdf', { ok: true, model: null, formats: [] }],
    ['EPSON PX-M6011F', ['application/pdf', 3, null], { ok: true, model: 'EPSON PX-M6011F', formats: ['application/pdf'] }],
  ]) {
    ports = [];
    const answer = ask({ type: 'printer_info', printer: '10.0.0.5:631' });
    await tick();
    ports[0].onMessage.emit({ type: 'printer_info', id: ports[0].sent[0].id, model, formats });
    assert.deepEqual(await answer, want);
  }
});

test('機種名: host の print_error はそのまま返す', async () => {
  const answer = ask({ type: 'printer_info', printer: '192.168.1.20' });
  await tick();
  ports[0].onMessage.emit({ type: 'print_error', id: ports[0].sent[0].id, message: 'プリンターは LAN のアドレス (10/8・172.16/12・192.168/16) だけです' });
  assert.deepEqual(await answer, { ok: false, error: 'プリンターは LAN のアドレス (10/8・172.16/12・192.168/16) だけです' });
  assert.equal(ports[0].closed, 1);
});

test('機種名: 古い host (printer_info を知らず log を返す) には、待たずに更新を促す', async () => {
  const answer = ask({ type: 'printer_info', printer: '192.168.1.20' });
  await tick();
  ports[0].onMessage.emit({ type: 'log', message: '読めないメッセージ: unknown variant `printer_info`' });
  assert.deepEqual(await answer, { ok: false, error: 'host が古いので使えません。host を更新してください' });
});

test('機種名: 答えが 15 秒来なければ諦める', async () => {
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    let got;
    const answer = ask({ type: 'printer_info', printer: '192.168.1.20' }).then((r) => (got = r));
    await tick();
    mock.timers.tick(14_999);
    await tick();
    assert.equal(got, undefined);
    mock.timers.tick(1);
    await answer;
    assert.equal(got.ok, false);
    assert.equal(ports[0].closed, 1);
  } finally {
    mock.timers.reset();
  }
});

test('機種名: 宛先が違えば host を起動せず invalid_printer', async () => {
  for (const printer of [undefined, '', 'printer.local', '8.8.8.8', '192.0.2.10:631', '192.168.1.20:9100', '172.32.0.1']) {
    assert.deepEqual(await ask({ type: 'printer_info', printer }), { ok: false, error: 'invalid_printer' });
  }
  assert.equal(ports.length, 0);
});

test('機種名: alc の画面以外からは受けない', async () => {
  assert.deepEqual(await ask({ type: 'printer_info', printer: '192.168.1.20' }, 'https://example.com'), { ok: false, error: 'origin' });
  assert.equal(ports.length, 0);
});

// ---- 端末の復旧 ({type:'flash_device'}、0.5.30〜) ----

test('復旧: host に 1 通送り、書き終わったら端末の番号を返して切る', async () => {
  const answer = ask({ type: 'flash_device', target: 'station-c6' });
  await tick();
  const [port] = ports;
  const [{ id, ...sent }] = port.sent;
  assert.deepEqual(sent, { type: 'flash_device', target: 'station-c6', serial: null });
  // 書いている間の 2 つ目は host を起動せずに断る
  assert.equal((await ask({ type: 'flash_device', target: 'station-c6' })).ok, false);
  assert.equal(ports.length, 1);
  port.onMessage.emit({ type: 'flash_done', id, serial: '84:C7:BB:00:00:01' });
  assert.deepEqual(await answer, { ok: true, serial: '84:C7:BB:00:00:01' });
  assert.equal(port.closed, 1);
});

test('復旧: 2 台以上あれば番号の一覧を返し、選んだ番号で頼み直せる', async () => {
  const first = ask({ type: 'flash_device', target: 'station-c6' });
  await tick();
  const devices = ['84:C7:BB:00:00:01', '84:C7:BB:00:00:02'];
  ports[0].onMessage.emit({ type: 'flash_error', id: ports[0].sent[0].id, message: '2 台以上', devices });
  assert.deepEqual(await first, { ok: false, error: '2 台以上', devices });
  const second = ask({ type: 'flash_device', target: 'station-c6', serial: devices[1] });
  await tick();
  assert.equal(ports[1].sent[0].serial, devices[1]);
  ports[1].onMessage.emit({ type: 'flash_done', id: ports[1].sent[0].id, serial: devices[1] });
  assert.equal((await second).ok, true);
});

test('復旧: 書いている途中で画面のタブが閉じても切らない', async () => {
  const answer = ask({ type: 'flash_device', target: 'station-c6' });
  await tick();
  chrome.tabs.onRemoved.emit(7);
  await tick();
  assert.equal(ports[0].closed, 0);
  ports[0].onMessage.emit({ type: 'flash_done', id: ports[0].sent[0].id, serial: 'a' });
  assert.equal((await answer).ok, true);
});

test('復旧: 知らない端末・崩れた番号・alc の画面以外では host を起動しない', async () => {
  for (const target of [undefined, '', 'cores3', 'https://example.com/x.bin']) {
    assert.deepEqual(await ask({ type: 'flash_device', target }), { ok: false, error: 'invalid_target' });
  }
  for (const serial of [5, '', '../x', 'COM3 --x']) {
    assert.deepEqual(await ask({ type: 'flash_device', target: 'station-c6', serial }), { ok: false, error: 'invalid_serial' });
  }
  assert.deepEqual(await ask({ type: 'flash_device', target: 'station-c6' }, 'https://example.com'), { ok: false, error: 'origin' });
  assert.equal(ports.length, 0);
});

// ---- パネルの「Station C6 を復旧」 ----

const press = (serial = null, sender = { id: 'test' }, kind = 'flash') => chrome.runtime.onMessage.emit({ type: 'recover', kind, serial }, sender, () => {});
const from = (sender) => new Promise((resolve) => onMessageExternal.emit({ type: 'cam_status' }, { origin: ORIGIN, ...sender }, resolve));
const settle = async () => {
  for (let i = 0; i < 5; i++) await tick();
};

test('パネルの復旧: 点呼の画面を退かしてから書き、結果を残す', async (t) => {
  moved = [];
  t.mock.timers.enable({ apis: ['Date'], now: Date.now() + 10 * 60_000 }); // 前のテストのタブは古い
  await from({ tab: { id: 20 } }); // 3 分より前に閉じた (もう送ってこない) 画面
  t.mock.timers.tick(4 * 60_000);
  await from({ tab: { id: 21 }, frameId: 0 });
  await from({ tab: { id: 9 }, frameId: 0 }); // 閉じたタブ: 替えられなくても続ける
  await from({ tab: { id: 22 }, frameId: 3 }); // 埋め込みの枠
  await from({ tab: { id: 23 }, origin: 'https://example.com' });
  press();
  await settle();
  assert.deepEqual(moved, [[21, 'flashing.html']]);
  assert.deepEqual(session.recover, { kind: 'flash', state: 'running' });
  const { id, ...sent } = ports[0].sent[0];
  assert.deepEqual(sent, { type: 'flash_device', target: 'station-c6', serial: null });
  // 書いている間: もう一度押しても何もしない。新しい拡張が入っても読み込み直さない
  const before = reloads;
  press();
  globalThis.fetch = async () => ({ json: async () => ({ version: '9.9.9' }) });
  chrome.alarms.onAlarm.emit({ name: 'alc-cam-watchdog' });
  await settle();
  assert.equal(ports.length, 1);
  assert.equal(reloads, before);
  ports[0].onMessage.emit({ type: 'flash_progress', id, stage: 'write', percent: 40 });
  await settle();
  assert.deepEqual(session.recover, { kind: 'flash', state: 'running', stage: 'write', percent: 40 });
  ports[0].onMessage.emit({ type: 'flash_done', id, serial: 'AA:01' });
  await settle();
  assert.deepEqual(session.recover, { kind: 'flash', state: 'done', serial: 'AA:01', report: undefined });
  chrome.alarms.onAlarm.emit({ name: 'alc-cam-watchdog' });
  await settle();
  assert.equal(reloads, before + 1);
  globalThis.fetch = async () => ({ json: async () => ({ version: '0.0.0' }) });
});

test('パネルの復旧: 2 台以上なら番号の一覧を残し、選んだ番号で書く。host が無ければ失敗を残す', async () => {
  press();
  await settle();
  ports[0].onMessage.emit({ type: 'flash_error', id: ports[0].sent[0].id, message: '2 台以上', devices: ['AA:01', 'AA:02'] });
  await settle();
  assert.deepEqual(session.recover, { kind: 'flash', state: 'error', message: '2 台以上', devices: ['AA:01', 'AA:02'] });
  press('AA:02');
  await settle();
  assert.equal(ports[1].sent[0].serial, 'AA:02');
  chrome.runtime.lastError = { message: 'not found' };
  ports[1].onDisconnect.emit();
  await settle();
  assert.equal(session.recover.state, 'error');
  assert.match(session.recover.message, /not found/);
});

test('パネルの診断: 画面を退かして host に聞き、結果を残す。書き込みとは同時に動かさない', async () => {
  moved = [];
  await from({ tab: { id: 30 }, frameId: 0 });
  press('AA:01', { id: 'test' }, 'diag');
  await settle();
  assert.deepEqual(moved, [[30, 'flashing.html']]);
  const { id, ...sent } = ports[0].sent[0];
  assert.deepEqual(sent, { type: 'diag_device', target: 'station-c6', serial: 'AA:01' });
  assert.equal((await ask({ type: 'flash_device', target: 'station-c6' })).ok, false);
  const report = { version: '1', nfc: true };
  ports[0].onMessage.emit({ type: 'diag_done', id, serial: 'AA:01', report });
  await settle();
  assert.deepEqual(session.recover, { kind: 'diag', state: 'done', serial: 'AA:01', report });
  // 点呼の画面からは頼めない
  assert.deepEqual(await ask({ type: 'diag_device', target: 'station-c6' }), { ok: false, error: 'unknown' });
});

test('パネルの復旧: つながっている端末を host に聞いて返す。パネル以外には答えない', async () => {
  const devices = [{ serial: 'AA:01', blinking: true }];
  const answer = new Promise((resolve) => chrome.runtime.onMessage.emit({ type: 'recover_check' }, { id: 'test' }, resolve));
  await tick();
  const { id, ...sent } = ports[0].sent[0];
  assert.deepEqual(sent, { type: 'flash_check' });
  ports[0].onMessage.emit({ type: 'flash_devices', id, devices });
  assert.deepEqual(await answer, { ok: true, devices });
  assert.equal(ports[0].closed, 1);
  chrome.runtime.onMessage.emit({ type: 'recover_check' }, { id: 'test', tab: { id: 1 } }, () => {});
  assert.equal(ports.length, 1);
});

test('パネルの復旧: パネル以外 (タブの中のページ・ほかの拡張) からは始めない', async () => {
  press(null, { id: 'test', tab: { id: 1 } });
  press(null, { id: 'other' });
  await settle();
  assert.equal(ports.length, 0);
});

test('パネルの復旧: 書いている間に worker が止まっていたら、起き直したときに失敗にする', async () => {
  session.recover = { kind: 'flash', state: 'running' };
  await import('../extension/lib/recover.js?restarted');
  await settle();
  assert.equal(session.recover.state, 'error');
});
