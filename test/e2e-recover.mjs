// パネルの「Station C6 を復旧」を本物の Chromium で通す: 点呼の画面 (偽物) → 退かす → 偽の host が答える → 元の画面に戻る。
//   cd test && npm install && npx playwright-core install chromium && node e2e-recover.mjs
// 端末には書かない (host は 2 秒待って答えるだけの偽物)。普通のタブと、アプリの形の窓 (popup) の両方で見る。

import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright-core';

const here = path.dirname(fileURLToPath(import.meta.url));
const EXT_ID = 'icmmpdjddlphkbokdalofdjpkcgfiggd';
const HOST_NAME = 'org.ippoan.alc_cam_host';
const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'alc-cam-recover-'));
await fs.mkdir(path.join(dir, 'NativeMessagingHosts'));
const hostBin = path.join(dir, 'fake-host.mjs');
// serial が無ければ「2 台以上」、あれば書けたと答える
await fs.writeFile(hostBin, `#!${process.execPath}
let buf = Buffer.alloc(0);
const out = (m) => { const b = Buffer.from(JSON.stringify(m)); const n = Buffer.alloc(4); n.writeUInt32LE(b.length); process.stdout.write(Buffer.concat([n, b])); };
process.stdin.on('end', () => process.exit());
process.stdin.on('data', (d) => {
  buf = Buffer.concat([buf, d]);
  while (buf.length >= 4 && buf.length >= 4 + buf.readUInt32LE()) {
    const n = buf.readUInt32LE();
    const m = JSON.parse(buf.subarray(4, 4 + n));
    buf = buf.subarray(4 + n);
    if (m.type === 'flash_check') { out({ type: 'flash_devices', id: m.id, devices: [{ serial: 'AA:01', blinking: false }, { serial: 'AA:02', blinking: true }] }); continue; }
    if (m.type === 'diag_device') {
      const report = { version: '0.1.0+old', published: '0.1.0+new', flavor: 'timecard-c6', nfc: false, bp_bonded: true, bp_enabled: true, crash: null, boot_log: true };
      setTimeout(() => out({ type: 'diag_done', id: m.id, serial: 'AA:01', report }), 2000);
      continue;
    }
    if (m.type !== 'flash_device') continue;
    out({ type: 'flash_progress', id: m.id, stage: 'write', percent: 40 });
    setTimeout(() => out(m.serial ? { type: 'flash_done', id: m.id, serial: m.serial } : { type: 'flash_error', id: m.id, message: '2 台以上つながっています', devices: ['AA:01', 'AA:02'] }), 2000);
  }
});
`, { mode: 0o755 });
await fs.writeFile(path.join(dir, 'NativeMessagingHosts', `${HOST_NAME}.json`),
  JSON.stringify({ name: HOST_NAME, description: 'fake', path: hostBin, type: 'stdio', allowed_origins: [`chrome-extension://${EXT_ID}/`] }));

const ext = path.join(here, '../extension');
const ctx = await chromium.launchPersistentContext(dir, {
  channel: 'chromium',
  headless: false,
  args: ['--headless=new', `--disable-extensions-except=${ext}`, `--load-extension=${ext}`],
});
try {
  await ctx.route(/^https:\/\/alc\.ippoan\.org\//, (r) => r.fulfill({ contentType: 'text/html', body: '<!doctype html><title>pwa</title>' }));
  const sw = ctx.serviceWorkers()[0] ?? (await ctx.waitForEvent('serviceworker'));
  const URL_ = 'https://alc.ippoan.org/?role=driver';
  const opened = async (page) => {
    await page.goto(URL_);
    // 点呼の画面は URL を書き換える (履歴は増やさない)。戻った後もその URL であること
    await page.evaluate(() => history.replaceState(null, '', '/?role=driver&tab=bp'));
    await page.evaluate((id) => chrome.runtime.sendMessage(id, { type: 'cam_status' }), EXT_ID);
    return page;
  };
  const tab = await opened(await ctx.newPage());
  const popupPage = ctx.waitForEvent('page');
  await sw.evaluate(() => void chrome.windows.create({ type: 'popup', url: 'about:blank' }));
  const popup = await opened(await popupPage);
  // 拡張に何も送っていない画面 (ほかのサイト) は触らない
  const other = await ctx.newPage();
  await other.goto('data:text/html,other');

  // サイドパネルは Playwright で開けないので、同じページをタブで開き、送り主だけパネルの形 (tab なし) にするため background から押す
  const panel = await ctx.newPage();
  await panel.setViewportSize({ width: 380, height: 700 });
  // パネルからの問い合わせは、送り主を tab なしにして background へ渡す (下の press と同じ)
  await panel.exposeFunction('askBackground', (m) =>
    sw.evaluate((x) => new Promise((r) => chrome.runtime.onMessage.dispatch(x, { id: chrome.runtime.id }, r)), m));
  await panel.addInitScript(() => { chrome.runtime.sendMessage = (m) => globalThis.askBackground(m); });
  await panel.goto(`chrome-extension://${EXT_ID}/panel.html`);
  const press = async (label, button = 'recover-start', running = '書いています 40%') => {
    const sent = panel.evaluate((id) => new Promise((r) => {
      const send = chrome.runtime.sendMessage;
      chrome.runtime.sendMessage = async (m) => { chrome.runtime.sendMessage = send; r(m); };
      document.getElementById(id).click();
    }), button);
    const msg = await sent;
    await sw.evaluate((m) => chrome.runtime.onMessage.dispatch(m, { id: chrome.runtime.id }, () => {}), msg);
    for (const p of [tab, popup]) await p.waitForURL(`chrome-extension://${EXT_ID}/flashing.html`, { timeout: 1500 });
    assert.equal(await panel.locator('#recover-start').isDisabled(), true);
    await panel.waitForFunction((t) => document.getElementById('recover-st').textContent.startsWith(t), running);
    if (process.env.SHOTS) {
      await tab.screenshot({ path: path.join(process.env.SHOTS, `flashing-${label}.png`) });
      await panel.screenshot({ path: path.join(process.env.SHOTS, `panel-running-${label}.png`) });
    }
    for (const p of [tab, popup]) await p.waitForURL('https://alc.ippoan.org/?role=driver&tab=bp', { timeout: 10_000 });
    assert.equal(other.url(), 'data:text/html,other');
    await panel.waitForFunction(() => !document.getElementById('recover-start').disabled);
    if (process.env.SHOTS) await panel.screenshot({ path: path.join(process.env.SHOTS, `panel-after-${label}.png`) });
    return panel.locator('#recover-st').textContent();
  };
  await panel.waitForFunction(() => /AA:02\)\nつなぎ直し/.test(document.getElementById('recover-usb').textContent));
  assert.match(await press('several'), /2 台以上/);
  await panel.locator('#recover-serial').selectOption('AA:02');
  // 戻った画面はまた送ってくる
  for (const p of [tab, popup]) await p.evaluate((id) => chrome.runtime.sendMessage(id, { type: 'cam_status' }), EXT_ID);
  assert.equal(await press('done'), '書き直しました (AA:02)');
  assert.equal(await panel.locator('#recover-serial').isHidden(), true);
  for (const p of [tab, popup]) await p.evaluate((id) => chrome.runtime.sendMessage(id, { type: 'cam_status' }), EXT_ID);
  assert.match(await press('diag', 'recover-diag', '診断しています'), /公開中の 0\.1\.0\+new と違います[^]*NFC: 見つかりません[^]*血圧計: 登録あり\n異常な再起動: 記録なし/);
  console.log('OK');
} finally {
  await ctx.close();
  await fs.rm(dir, { recursive: true, force: true });
}
