// 携帯で点呼 (0.5.28〜、Refs ippoan/alc-app#1237): 点呼の画面が chrome.runtime.connect(拡張, {name:'phone-tenko'}) でつないでいる間だけ、
// このためだけの host (カメラの host とは別のプロセス) を動かし、画面の beacon を host へ、host の heard・state を画面へ渡す。
// 画面が閉じる (port が切れる) と host の stdin が閉じ、host はビーコンを止めて終わる。host が終わったら画面の port も切る
// (つなぎ直すのは画面の仕事)。host とつないだ port が service worker を生かす。docs/extension-messages.md

import { fromPwa } from './config.js';
import { HOST_NAME } from './host.js';

export const PHONE_TENKO_PORT = 'phone-tenko';
const OLD_HOST = 'host が古いので使えません。host を更新してください';

/** @param {chrome.runtime.Port} page onConnectExternal で来た port */
export function connectPhoneTenko(page) {
  // externally_connectable の上に、origin でも確かめる。違えば host を起動しない
  if (page.name !== PHONE_TENKO_PORT || !fromPwa(page.sender)) return page.disconnect();

  const host = chrome.runtime.connectNative(HOST_NAME);
  let on = false;
  let open = true;
  const state = (message) => page.postMessage({ type: 'state', on, message });
  /** host が使えない: 理由を伝えて両方切る */
  const down = (message) => {
    if (!open) return;
    open = false;
    on = false;
    state(message);
    host.disconnect();
    page.disconnect();
  };

  page.onMessage.addListener((m) => {
    if (!open || m?.type !== 'beacon') return;
    if (typeof m.value !== 'string' || !/^[0-9a-f]{16}$/i.test(m.value) || !Number.isFinite(m.until_ms) || m.until_ms < 0) return state('ビーコンの値の形が違います');
    host.postMessage({ type: 'beacon', value: m.value, until_ms: Math.floor(m.until_ms) });
  });
  page.onDisconnect.addListener(() => {
    void chrome.runtime.lastError;
    open = false;
    host.disconnect();
  });
  host.onMessage.addListener((m) => {
    if (!open) return;
    if (m.type === 'state') on = m.on;
    if (m.type === 'state' || m.type === 'heard') page.postMessage(m);
    // beacon を知らない古い host
    if (m.type === 'log' && m.message?.startsWith('読めないメッセージ')) down(OLD_HOST);
  });
  host.onDisconnect.addListener(() => down(`host に繋がりません: ${chrome.runtime.lastError?.message ?? 'host が終了しました'}`));
}
