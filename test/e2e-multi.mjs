// 1 台の拠点 PC で複数のカメラを配る通しの確認 (0.5.0〜。e2e.mjs と同じ道具立て):
//   NVR のように 1 つの host:port でチャンネルをパスで分けるカメラ (/trackID=1・/trackID=2) を、1 つの拡張が同時に配る。
//   1. /cameras/mine が 2 台を返すと、カメラごとに cam-room へ入り、host を 1 台ずつ起動して RTSP を 2 本張る
//      (同じ host:port でも排他の印はパスごと。host/src/lock.rs)
//   2. 見る人は 2 台のどちらも見られる (それぞれの部屋に、それぞれの host から offer が来て映る)
//   3. 担当カメラが 1 台に減ると、外れたカメラだけ TEARDOWN し、残ったカメラの RTSP と見る人はそのまま
//   4. 状態の cameras に 2 台が並び、上位の欄 (assigned・signal 等) は先頭のカメラ (0.4.x と同じ形)
//
//   cargo build -p alc-cam-host && cd test && npm install && npx playwright-core install chromium && node e2e-multi.mjs

import { execSync } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright-core';
import { startFakeRtsp } from './fake-rtsp.mjs';
import { startSignaling } from './signaling.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const EXT_ID = 'icmmpdjddlphkbokdalofdjpkcgfiggd';
const HOST_NAME = 'org.ippoan.alc_cam_host';
const HOST_BIN = path.resolve(here, '../target/debug/alc-cam-host');
const SIG_PORT = 8793;
const RTSP_PORT = 8556;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const lanIp = Object.values(os.networkInterfaces()).flat().find((a) => a.family === 'IPv4' && !a.internal)?.address;

async function waitFor(fn, ms, label) {
  const until = Date.now() + ms;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > until) throw new Error(`timeout: ${label}`);
    await sleep(250);
  }
}

const hostPids = () => {
  try {
    return execSync('pgrep -x alc-cam-host').toString().trim().split('\n').filter(Boolean);
  } catch {
    return [];
  }
};

const CAM_USER = 'admin';
const CAM_PASS = 'multi-pass';
// 偽の NVR (1 つの host:port。パスは何でも受ける)
const nvr = startFakeRtsp({ host: lanIp, port: RTSP_PORT, user: CAM_USER, pass: CAM_PASS });
const entry = (id, name, track) => ({ id, name, rank: 1, rtsp: { host: lanIp, port: RTSP_PORT, path: `trackID=${track}`, username: CAM_USER, password: CAM_PASS } });
const CAM1 = entry('nvr-cam-1', '構内１', 1);
const CAM2 = entry('nvr-cam-2', '国道側出入口', 2);
const TOKEN = `eyJhbGciOiJIUzI1NiJ9.${Buffer.from(JSON.stringify({ role: 'device-cam-host', sub: 'alarm:pc-hq' })).toString('base64url')}.sig`;
const mine = { tokens: [TOKEN], cameras: [CAM1, CAM2] };
const signaling = startSignaling({ port: SIG_PORT, mine });

const results = {};
const viewerBrowser = await chromium.launch({ executablePath: process.env.CHROME ?? '/usr/bin/google-chrome', headless: true });
let ctx;
try {
  const userDataDir = await fs.mkdtemp(path.join(os.tmpdir(), 'alc-cam-multi-'));
  await fs.mkdir(path.join(userDataDir, 'NativeMessagingHosts'));
  await fs.writeFile(
    path.join(userDataDir, 'NativeMessagingHosts', `${HOST_NAME}.json`),
    JSON.stringify({ name: HOST_NAME, description: 'alc-cam host (e2e)', path: HOST_BIN, type: 'stdio', allowed_origins: [`chrome-extension://${EXT_ID}/`] }),
  );
  const extDir = await fs.mkdtemp(path.join(os.tmpdir(), 'alc-cam-multi-ext-'));
  await fs.cp(path.join(here, '../extension'), extDir, { recursive: true });
  ctx = await chromium.launchPersistentContext(userDataDir, {
    channel: 'chromium',
    headless: false,
    args: ['--headless=new', `--disable-extensions-except=${extDir}`, `--load-extension=${extDir}`],
  });
  await ctx.route(/^https:\/\/alc\.ippoan\.org\//, (route) => route.fulfill({ contentType: 'text/html', body: '<!doctype html><title>pwa</title>' }));
  const sw = ctx.serviceWorkers()[0] ?? (await ctx.waitForEvent('serviceworker'));
  sw.on('console', (m) => console.log('[sw]', m.text()));
  await waitFor(() => sw.evaluate(() => !!globalThis.chrome?.storage), 10_000, 'chrome.storage');
  await sw.evaluate((s) => chrome.storage.local.set(s), { signalingUrl: `ws://127.0.0.1:${SIG_PORT}`, apiUrl: `http://127.0.0.1:${SIG_PORT}` });
  const pwa = await ctx.newPage();
  await pwa.goto('https://alc.ippoan.org/tenko');
  const send = (msg) => pwa.evaluate(([id, m]) => chrome.runtime.sendMessage(id, m), [EXT_ID, msg]);
  const status = async () => (await send({ type: 'cam_status' })).status;

  // 1. 鍵が届くと 2 台とも配る: 部屋 2 つ・host 2 つ・RTSP 2 本
  await send({ type: 'cam_host_token', token: TOKEN, exp: Math.floor(Date.now() / 1000) + 900 });
  await waitFor(() => nvr.stats.active === 2 && hostPids().length === 2, 20_000, '2 台ぶんの RTSP と host');
  results.joined = signaling.deviceTokens.map((d) => d.site);
  results.afterStart = { active: nvr.stats.active, hosts: hostPids().length, sessions: nvr.stats.sessions };
  results.status = await waitFor(async () => {
    const st = await status();
    return st?.cameras?.length === 2 && st.cameras.every((c) => c.signal[0] === '接続済み') ? st : null;
  }, 15_000, '状態に 2 台');

  // 2. 見る人は 2 台のどちらも見られる
  const view = async (site) => {
    const page = await viewerBrowser.newPage();
    await page.goto(`http://localhost:${SIG_PORT}/viewer.html?site=${site}`);
    const state = await waitFor(
      async () => {
        const st = await page.evaluate(() => ({ ...window.camState }));
        return st.offers >= 1 && (st.framesDecoded ?? 0) > 15 ? st : null;
      },
      30_000,
      `${site} の映像`,
    );
    return { page, state };
  };
  const v1 = await view(CAM1.id);
  const v2 = await view(CAM2.id);
  results.view1 = v1.state;
  results.view2 = v2.state;

  // 3. 担当カメラが 1 台に減る (2 台目を外す): 外れた 2 台目だけ TEARDOWN、1 台目の RTSP と見る人はそのまま
  const offers1 = await v1.page.evaluate(() => window.camState.offers);
  const teardowns = nvr.stats.teardowns;
  const sessions = nvr.stats.sessions;
  mine.cameras = [CAM1];
  const r = await send({ type: 'cam_control', action: 'refetch' });
  results.refetch = r?.ok;
  await waitFor(() => nvr.stats.active === 1 && hostPids().length === 1, 15_000, '外れたカメラだけ止まる');
  await sleep(2_000);
  const decodedBefore = await v1.page.evaluate(() => window.camState.framesDecoded ?? 0);
  await sleep(2_000);
  results.afterShrink = {
    active: nvr.stats.active,
    hosts: hostPids().length,
    teardowns: nvr.stats.teardowns - teardowns,
    newSessions: nvr.stats.sessions - sessions,
    offers1: (await v1.page.evaluate(() => window.camState.offers)) - offers1,
    stillDecoding: (await v1.page.evaluate(() => window.camState.framesDecoded ?? 0)) > decodedBefore,
  };
  results.statusAfterShrink = await status();
} catch (e) {
  results.error = String(e);
} finally {
  results.nvr = { ...nvr.stats };
  await ctx?.close();
  await viewerBrowser.close();
  nvr.close();
  signaling.close();
}

console.log(JSON.stringify({ ...results, status: results.status && { cameras: results.status.cameras, assigned: results.status.assigned } }, null, 1));
const checks = results.error ? {} : {
  // 同じ host:port の 2 チャンネルを、host 2 つで同時に張る (排他の印はパスごと)
  joinsBothRooms: results.joined.includes(CAM1.id) && results.joined.includes(CAM2.id),
  twoRtspOnOneNvr: results.afterStart.active === 2 && results.afterStart.hosts === 2 && results.afterStart.sessions === 2 && results.nvr.maxActive === 2,
  // 状態の cameras に 2 台、上位の欄は先頭のカメラ
  statusListsBoth: results.status.cameras.map((c) => c.id).join() === `${CAM1.id},${CAM2.id}` &&
    results.status.assigned?.id === CAM1.id && results.status.config[0].includes('2 台') && results.status.signal[0] === '接続済み',
  // どちらのカメラも見られる
  viewsBoth: results.view1.framesDecoded > 15 && results.view2.framesDecoded > 15,
  // 外れたカメラだけ止め、残ったカメラは張り直さず見る人もそのまま
  shrinkKeepsOther: results.refetch === true && results.afterShrink.active === 1 && results.afterShrink.hosts === 1 &&
    results.afterShrink.teardowns === 1 && results.afterShrink.newSessions === 0 && results.afterShrink.offers1 === 0 &&
    results.afterShrink.stillDecoding && results.statusAfterShrink.cameras.length === 1,
  // パスワード・鍵は状態に出さない
  noSecretInStatus: !JSON.stringify(results.status).includes(CAM_PASS) && !JSON.stringify(results.status).includes(TOKEN),
};
console.log(JSON.stringify(checks, null, 1));
const ok = !results.error && Object.values(checks).every(Boolean);
console.log(ok ? 'E2E MULTI OK' : 'E2E MULTI NG');
process.exit(ok ? 0 : 1);
