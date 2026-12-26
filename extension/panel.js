// サイドパネル = 状態の表示と「開始/停止」だけ (拠点とカメラは DB から決まるので入力欄は無い)。
// 配信の本体は background.js (service worker) にあり、パネルを閉じても止まらない。やり取りは chrome.storage だけ:
//   「停止」(local の enabled) をここで書く → background が storage.onChanged で拾って繋ぎ直す
//   状態 (session) を background が書く → ここで storage.onChanged を見て描く

import { IDIS_KEY } from './lib/idis.js';
import { DEFAULTS, RECOVER_KEY, STATUS_KEY, loadSettings, setEnabled } from './lib/settings.js';

// サイドパネルの無い Chrome (Windows 7 の Chrome 109) では吹き出しで出る (background.js の setPopup)。見た目は panel.css の html.popup
const POPUP = !chrome.sidePanel;
document.documentElement.classList.toggle('popup', POPUP);

const $ = (id) => document.getElementById(id);
const toggle = $('toggle');

function setStatus(id, [text, cls]) {
  const el = $(id);
  el.textContent = text;
  el.className = cls;
}

/** 鍵の期限 → 表示 (切れても配信は写しで続く) */
function tokenLabel(exp, now = Date.now()) {
  if (!exp) return ['なし (点呼の画面を開くと届きます)', 'warn'];
  const at = new Date(exp).toLocaleTimeString('ja-JP', { hour: '2-digit', minute: '2-digit' });
  return exp > now ? [`あり (${at} まで)`, 'ok'] : [`期限切れ (${at})。配信は続けます`, ''];
}

/** 配信の順位と待機 (順位を知らなければ '-') */
function rankLabel(st) {
  if (!st.rank) return ['-', ''];
  const head = `${st.rank} 位${st.rank === 1 ? ' (主)' : ''}`;
  return st.standby ? [`${head}・待機中 (上位の端末が配信中)`, ''] : [head, 'ok'];
}

/** 見る人と映像の状態 → [見る人, 映像] */
function viewerLabels(vs) {
  const count = [vs.length ? `${vs.length} 人` : 'なし', vs.length ? 'ok' : ''];
  if (!vs.length) return [count, ['-', '']];
  const ok = vs.filter((v) => v.ok).length;
  const other = vs.filter((v) => !v.ok).map((v) => v.message);
  const text = [ok ? `接続 (P2P) ${ok} 人` : '', ...new Set(other)].filter(Boolean).join(' / ');
  return [count, [text, ok === vs.length ? 'ok' : '']];
}

/** カメラ 1 台ぶんの行 (0.4.x の拡張が書いた状態には cameras が無いので、上位の欄から 1 台ぶん作る) */
function cameraRows(st) {
  if (Array.isArray(st.cameras)) return st.cameras;
  return st.assigned ? [{ ...st.assigned, rank: st.rank, standby: st.standby, host: st.host, signal: st.signal, camera: st.camera, viewers: st.viewers }] : [];
}

function renderCameras(st) {
  const box = $('cams');
  box.replaceChildren();
  for (const c of cameraRows(st)) {
    const sec = document.createElement('section');
    const h = document.createElement('h2');
    h.textContent = c.name;
    const dl = document.createElement('dl');
    dl.className = 'status';
    const [viewer, peer] = viewerLabels(c.viewers ?? []);
    const rows = [
      ['順位', rankLabel(c)],
      ['host', c.host],
      ['シグナリング', c.signal],
      ['見る人', viewer],
      ['カメラ', c.camera],
      ['映像', peer],
    ];
    for (const [label, [text, cls]] of rows) {
      const dt = document.createElement('dt');
      dt.textContent = label;
      const dd = document.createElement('dd');
      dd.textContent = text;
      dd.className = cls;
      dl.append(dt, dd);
    }
    sec.append(h, dl);
    box.append(sec);
  }
}

/** 吹き出し: 拡張と host の版、最後の更新の確認の結果 */
function renderPopup(st) {
  $('pop-ext').textContent = `v${chrome.runtime.getManifest().version}`;
  $('pop-host').textContent = st?.hostVersion ? `v${st.hostVersion}` : 'まだ分かりません';
  $('pop-host').classList.toggle('unknown', !st?.hostVersion);
  const checking = st?.updateState === 'checking';
  $('pop-check').disabled = checking;
  $('pop-check').textContent = checking ? '確認中…' : '今すぐ確認';
  const [text, cls] = st?.updateState ? st.update : ['「今すぐ確認」を押すと、host の版を調べて、新しい版があれば入れます', 'note'];
  // 版は上に大きく出ているので、文言の頭の版は落とす
  setStatus('pop-update', [text.replace(/^拡張 v[\d.]+・host v[\d.]+:? ?/, '').replace(/^\((.+?)\)/, '$1'), cls]);
}

let lastStatus = null;
function renderStatus(st) {
  if (POPUP) renderPopup(st);
  if (!st) return;
  lastStatus = st;
  setStatus('st-token', tokenLabel(st.tokenExp));
  if (st.config) setStatus('st-config', st.config);
  if (st.update) setStatus('st-update', st.update);
  renderCameras(st);
}

function renderToggle(enabled) {
  toggle.textContent = enabled ? '停止' : '開始';
  toggle.classList.toggle('running', enabled);
}

toggle.addEventListener('click', async () => {
  const { enabled } = await loadSettings();
  await setEnabled(!enabled);
});

for (const id of ['update-check', 'pop-check']) $(id).addEventListener('click', () => chrome.runtime.sendMessage({ type: 'update_check' }));

// 期限切れの表示を進める
setInterval(() => lastStatus && setStatus('st-token', tokenLabel(lastStatus.tokenExp)), 30_000);

chrome.storage.onChanged.addListener((changes, area) => {
  if (area === 'session' && changes[STATUS_KEY]) renderStatus(changes[STATUS_KEY].newValue);
  if (area === 'session' && changes[IDIS_KEY]) renderIdisJob(changes[IDIS_KEY].newValue);
  if (area === 'session' && changes[RECOVER_KEY]) renderRecover(changes[RECOVER_KEY].newValue);
  if (area === 'local' && changes.enabled) renderToggle(changes.enabled.newValue ?? DEFAULTS.enabled);
});

const initial = await loadSettings();
renderToggle(initial.enabled);
renderStatus((await chrome.storage.session.get(STATUS_KEY))[STATUS_KEY]);

// ---- Station C6 の復旧 (0.5.30〜) ----------------------------------------------
// 端末が 2 台以上あると host が書かずに番号の一覧を返すので、選んでもう一度押してもらう

for (const [id, kind] of [['recover-start', 'flash'], ['recover-diag', 'diag']]) {
  $(id).addEventListener('click', () => {
    $('recover-start').disabled = $('recover-diag').disabled = true;
    const sel = $('recover-serial');
    chrome.runtime.sendMessage({ type: 'recover', kind, serial: (!sel.hidden && sel.value) || null });
  });
}

/** 診断の結果 → [文言, class] */
function diagLabel({ serial, report: r }) {
  const old = r.version && r.published && r.version !== r.published;
  const other = r.flavor !== 'timecard-c6';
  const lines = [
    `診断しました (${serial})`,
    other && 'Station C6 と名乗っていません。別の端末なら、復旧しないでください',
    `ファーム: ${r.version ?? '分かりません'}${old ? ` (公開中の ${r.published} と違います)` : r.published ? ' (公開中の版)' : ' (公開中の版は取れませんでした)'}`,
    `NFC: ${{ true: '使えます', false: '見つかりません。NFC の線を確かめてください' }[r.nfc] ?? '分かりません'}`,
    `血圧計: ${{ true: '登録あり', false: '登録なし' }[r.bp_bonded] ?? '分かりません'}${r.bp_enabled === false ? ' (使わない設定)' : ''}`,
    `異常な再起動: ${r.crash ? `記録あり (${r.crash})` : r.boot_log ? '記録なし' : '分かりません (起動の記録が残っていません)'}`,
  ];
  return [lines.filter(Boolean).join('\n'), other || old || r.nfc === false || r.crash ? 'warn' : 'ok'];
}

let checking = false;

/** つながっている端末を数秒見る (ポートは開かない) */
async function checkUsb() {
  if (checking) return;
  checking = $('recover-check').disabled = true;
  setStatus('recover-usb', ['調べています… (数秒)', '']);
  const r = await chrome.runtime.sendMessage({ type: 'recover_check' }).catch((e) => ({ ok: false, error: e.message }));
  checking = false;
  $('recover-check').disabled = $('recover-start').disabled;
  setStatus('recover-usb', usbLabel(r));
}

function usbLabel(r) {
  if (!r?.ok) return [`調べられません: ${r?.error ?? '答えがありません'}`, 'warn'];
  if (!r.devices.length) return ['端末が見つかりません', 'warn'];
  const line = (d) => `見つかりました (${d.serial})${d.blinking ? '\nつなぎ直しを繰り返しています。中身が空か、壊れている見込みです。復旧してください' : '。USB は切れていません。動いているかは「診断」で分かります'}`;
  return [r.devices.map(line).join('\n'), r.devices.some((d) => d.blinking) ? 'warn' : ''];
}

$('recover-check').addEventListener('click', checkUsb);

let wasRunning = false;
function renderRecover(job) {
  // 書き終わったら、起動できたかを見せる
  if (wasRunning && job?.state !== 'running') {
    // 答えない端末に「見つかりました」と並べて食い違わせない (診断の文言だけにする)
    if (job?.kind === 'diag' && job.state === 'error') setStatus('recover-usb', ['', '']);
    else checkUsb();
  }
  wasRunning = job?.state === 'running';
  const running = job?.state === 'running';
  $('recover-start').disabled = $('recover-diag').disabled = running;
  const sel = $('recover-serial');
  // 書いている間は選んだ物を見せたままにする
  if (!running) {
    const devices = job?.devices ?? [];
    sel.replaceChildren(...devices.map((d) => new Option(d, d)));
    sel.hidden = !devices.length;
  }
  sel.disabled = running;
  $('recover-check').disabled = running || checking;
  if (running && job.kind === 'diag') return setStatus('recover-st', ['診断しています… 端末の USB を抜かないでください', '']);
  if (running) {
    const stage = { download: 'ファームを取っています', search: '端末を探しています', write: `書いています ${job.percent}%` }[job.stage] ?? '始めています';
    return setStatus('recover-st', [`${stage}… 端末の USB を抜かないでください`, '']);
  }
  if (job?.state === 'done' && job.kind === 'diag') return setStatus('recover-st', diagLabel(job));
  if (job?.state === 'done') return setStatus('recover-st', [`書き直しました (${job.serial})`, 'ok']);
  setStatus('recover-st', job ? [`${job.kind === 'diag' ? '診断' : '書き直し'}できませんでした: ${job.message}`, 'warn'] : ['', '']);
}

renderRecover((await chrome.storage.session.get(RECOVER_KEY))[RECOVER_KEY]);
if (!POPUP && !wasRunning) checkUsb();

// ---- IDIS の NVR の録画 (0.5.8〜) ------------------------------------------------
// 一覧 → 日を選ぶ → 時 × カメラの表 (録画のある枠を押すとその 1 時間を開始・終了に入れる) → 取り出し。
// 取り出しは background が host に頼み、途中経過と結果は storage.session の IDIS_KEY に来る

const idis = (action, extra = {}) => chrome.runtime.sendMessage({ type: 'idis', action, ...extra });
let idisLabels = Array.from({ length: 8 }, (_, i) => `CH${i + 1}`);

function idisNote(id, text, cls = 'note') {
  const el = $(id);
  el.textContent = text;
  el.className = cls;
}

function fillIdisCams() {
  const sel = $('idis-cam');
  const cur = sel.value;
  sel.replaceChildren(...idisLabels.map((label, i) => new Option(label, String(i))));
  if (cur) sel.value = cur;
}

const pad = (n) => String(n).padStart(2, '0');

/** h 時の 1 時間を開始・終了に入れる */
function setIdisRange(date, h, cam) {
  $('idis-cam').value = String(cam);
  $('idis-from').value = `${date}T${pad(h)}:00:00`;
  $('idis-to').value = h === 23 ? `${date}T23:59:59` : `${date}T${pad(h + 1)}:00:00`;
}

function renderIdisHours(date, hours) {
  const table = $('idis-hours');
  table.replaceChildren();
  const cams = [...new Set(hours.flat())].sort((a, b) => a - b);
  if (!cams.length) {
    table.hidden = true;
    idisNote('idis-list-st', `${date} は録画がありません`);
    return;
  }
  const head = table.insertRow();
  head.append(Object.assign(document.createElement('th'), { textContent: '時' }));
  for (const c of cams) head.append(Object.assign(document.createElement('th'), { textContent: idisLabels[c] ?? `CH${c + 1}`, title: idisLabels[c] ?? '' }));
  hours.forEach((list, h) => {
    if (!list.length) return;
    const row = table.insertRow();
    row.append(Object.assign(document.createElement('th'), { textContent: `${pad(h)}時` }));
    for (const c of cams) {
      const td = row.insertCell();
      if (list.includes(c)) {
        td.className = 'rec';
        td.textContent = '■';
        td.title = `${idisLabels[c]} ${pad(h)}:00〜 を選ぶ`;
        td.addEventListener('click', () => setIdisRange(date, h, c));
      }
    }
  });
  table.hidden = false;
  idisNote('idis-list-st', '録画のある枠を押すと、その 1 時間を開始・終了に入れます');
}

async function loadIdisDay() {
  const date = $('idis-day').value;
  if (!date) return;
  idisNote('idis-list-st', `${date} の時間ごとの録画を読んでいます…`);
  const r = await idis('list_day', { date });
  if (!r?.ok) return idisNote('idis-list-st', r?.error ?? '読めませんでした', 'warn');
  idisLabels = r.cameras;
  fillIdisCams();
  renderIdisHours(r.date, r.hours);
}

$('idis-list').addEventListener('click', async () => {
  idisNote('idis-list-st', 'NVR から録画のある日を読んでいます…');
  const r = await idis('list');
  if (!r?.ok) return idisNote('idis-list-st', r?.error ?? '読めませんでした', 'warn');
  idisLabels = r.cameras;
  fillIdisCams();
  const sel = $('idis-day');
  const days = [...r.days].reverse(); // 新しい日から
  sel.replaceChildren(...days.map((d) => new Option(`${d.date} (${d.cams.map((c) => `CH${c + 1}`).join(' ')})`, d.date)));
  sel.hidden = !days.length;
  if (!days.length) return idisNote('idis-list-st', '録画がありません');
  await loadIdisDay();
});
$('idis-day').addEventListener('change', loadIdisDay);

$('idis-fetch').addEventListener('click', async () => {
  const r = await idis('fetch', { cam: Number($('idis-cam').value), from: $('idis-from').value, to: $('idis-to').value });
  if (!r?.ok) idisNote('idis-fetch-st', r?.error ?? '始められませんでした', 'warn');
});
$('idis-cancel').addEventListener('click', () => idis('cancel'));

const mb = (b) => `${((b ?? 0) / 1e6).toFixed(1)} MB`;

function renderIdisJob(job) {
  const running = job?.state === 'running';
  $('idis-fetch').disabled = running;
  $('idis-cancel').hidden = !running;
  if (!job) return idisNote('idis-fetch-st', '');
  const what = `${idisLabels[job.cam] ?? `CH${job.cam + 1}`} ${job.from.replace('T', ' ')} 〜 ${job.to.replace('T', ' ')}`;
  if (running) {
    const at = job.time ? `${job.time} まで ` : '';
    return idisNote('idis-fetch-st', `取り出し中: ${what} … ${at}${job.frames ?? 0} フレーム ${mb(job.bytes)}`, '');
  }
  if (job.state === 'done') {
    const size = job.width ? ` ${job.width}x${job.height}` : '';
    const gaps = job.gaps ? `、途切れ ${job.gaps} か所` : '';
    return idisNote('idis-fetch-st', `保存しました: ${job.path}\n(${job.first} 〜 ${job.last}${size}、${job.frames} フレーム${gaps}、${mb(job.bytes)})`, 'ok');
  }
  idisNote('idis-fetch-st', `失敗: ${what}: ${job.message}`, 'warn');
}

// Windows 7 (Chrome 109。サイドパネルが無くポップアップで出る) には IDIS の録画を出さない (32 ビットの host にも入っていない)
$('idis').hidden = POPUP;
fillIdisCams();
renderIdisJob((await chrome.storage.session.get(IDIS_KEY))[IDIS_KEY]);
