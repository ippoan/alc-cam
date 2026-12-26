// パネルの「Station C6 を復旧」と「診断」(0.5.30〜)。点呼の画面が端末のポートを掴んでいると host が開けないので、画面をいったん
// flashing.html に替え (= ページが閉じてポートを放す)、終わったら (失敗しても) flashing.js が履歴を 1 つ戻して元の画面に返す。
//
// 権限は増やさない (URL でタブを探す tabs.query は権限が要る)。点呼の画面は 5 秒ごとに cam_status を送ってくるので、
// 送り主のタブの番号を覚えておく。途中経過と結果は storage.session の RECOVER_KEY に置き、パネルと flashing.js が見る。

import { RECOVER_KEY } from './settings.js';

const TABS_KEY = 'pwaTabs';
/** 最後に送ってきてからこの間は、点呼の画面が開いているとみる (隠れたタブの間隔は 1 分まで延びる) */
const TAB_FRESH_MS = 3 * 60_000;
/** 覚えたタブを storage に書き直す間隔 */
const TAB_SAVE_MS = 30_000;

/** タブの番号 → 最後に送ってきた時刻 */
const tabs = new Map();
/** @type {null | {kind: 'flash' | 'diag', state: 'running' | 'done' | 'error', stage?: string, percent?: number, serial?: string, message?: string, devices?: string[], report?: object}} */
let job = null;

const setJob = (j) => chrome.storage.session.set({ [RECOVER_KEY]: (job = j) });

const loaded = chrome.storage.session
  .get([TABS_KEY, RECOVER_KEY])
  .then(async (s) => {
    for (const [id, at] of s[TABS_KEY] ?? []) if (!tabs.has(id)) tabs.set(id, at);
    // 書いている間に worker が止まった: host も終わっているので、待っている画面を返す
    if (s[RECOVER_KEY]?.state === 'running') await setJob({ kind: s[RECOVER_KEY].kind, state: 'error', message: '途中で止まりました。もう一度やり直してください' });
  })
  .catch((e) => console.warn('recover', e));

const saveTabs = () => chrome.storage.session.set({ [TABS_KEY]: [...tabs] }).catch((e) => console.warn('storage.session', e));

/** 点呼の画面から何か届いた: そのタブを覚える */
export function notePwaTab(sender, now = Date.now()) {
  const id = sender.tab?.id;
  if (id === undefined || sender.frameId) return;
  const before = tabs.get(id) ?? 0;
  tabs.set(id, now);
  if (now - before < TAB_SAVE_MS) return;
  for (const [t, at] of tabs) if (now - at > TAB_FRESH_MS) tabs.delete(t);
  loaded.then(saveTabs);
}

/**
 * 点呼の画面を退かして、書くか診断する
 * @param {'flash' | 'diag'} kind
 * @param {(onProgress: (stage: string, percent: number) => void) => Promise<{ok: boolean, serial?: string, error?: string, devices?: string[], report?: object}>} run
 */
export async function recover(kind, run) {
  await loaded;
  if (job?.state === 'running') return;
  // 先に印を書く (flashing.js は running でなければすぐ戻る)
  await setJob({ kind, state: 'running' });
  let r;
  try {
    const open = [...tabs].filter(([, at]) => Date.now() - at <= TAB_FRESH_MS).map(([id]) => id);
    const url = chrome.runtime.getURL('flashing.html');
    // もう閉じたタブは失敗するだけ
    await Promise.all(open.map((id) => chrome.tabs.update(id, { url }).catch((e) => console.warn('tabs.update', e))));
    // 退かしたタブは忘れる (戻った画面がまた送ってくる)
    for (const id of open) tabs.delete(id);
    await saveTabs();
    r = await run((stage, percent) => setJob({ kind, state: 'running', stage, percent }));
  } catch (e) {
    r = { ok: false, error: e.message };
  }
  await setJob(r.ok ? { kind, state: 'done', serial: r.serial, report: r.report } : { kind, state: 'error', message: r.error, devices: r.devices ?? [] });
}
