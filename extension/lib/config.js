// 担当カメラを DB から引く (docs: alc-cam の拠点 PC の設定を DB 主体にする設計)。
//
//   点呼の PWA (https://alc.ippoan.org) ─chrome.runtime.sendMessage({type:'cam_host_token', token, exp})─▶ background
//   background ─GET ${apiUrl}/device-data-proxy/api/cam-clips/cameras/mine (Bearer 鍵)─▶ auth-worker ─▶ alc-cam ingest
//     → { cameras: [{ id, name, rank, rtsp: { host, port, path, username, password } | null }] }
//   rank = この端末の配信担当の順位 (1 = 主。並びは rank の順なので先頭が最も上位)。cam-room に ?rank= で付ける
//
// 鍵は role=device-cam-host の device JWT (TTL 900 秒、PWA が期限の 60 秒前に取り直して渡し直す)。
// /device-data-proxy は Bearer の device JWT を直接検証する口なので、alc-app の /api/proxy (cookie を優先する) を通さない。

export const PWA_ORIGIN = 'https://alc.ippoan.org';
export const MINE_PATH = '/device-data-proxy/api/cam-clips/cameras/mine';

/** 送り主が点呼の PWA か (externally_connectable の上に、origin でも確かめる) */
export const fromPwa = (sender) => sender?.origin === PWA_ORIGIN;

/**
 * 印刷の宛先 ({type:'print_pdf', printer}) を検める。auth-worker の保存時・host (host/src/print.rs) と同じ規則:
 * IPv4 のプライベート範囲 (10/8・172.16/12・192.168/16) の `a.b.c.d` か `a.b.c.d:631` (port は 631 だけ)。ホスト名は不可。
 * 正しければ `a.b.c.d:631`、違えば null
 */
export function printerAddr(printer) {
  if (typeof printer !== 'string') return null;
  const m = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})(?::631)?$/.exec(printer);
  if (!m) return null;
  const o = m.slice(1);
  // 0 で始まる 2 桁以上 (8 進と紛らわしい) は host と同じく受けない
  if (o.some((x) => (x.length > 1 && x[0] === '0') || Number(x) > 255)) return null;
  const [a, b] = o.map(Number);
  if (a === 10 || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168)) return `${o.join('.')}:631`;
  return null;
}

/** 点呼の画面から送れる操作 ({type:'cam_control', action}) */
export const CONTROL_ACTIONS = ['stop', 'start', 'update_check', 'refetch'];

/** onMessageExternal で来た値を検める。正しければ {token, exp (ミリ秒)}、違えば null */
export function parseTokenMessage(msg, sender) {
  if (!fromPwa(sender) || msg?.type !== 'cam_host_token') return null;
  const { token, exp } = msg;
  if (typeof token !== 'string' || !/^[\w-]+\.[\w-]+\.[\w-]+$/.test(token) || token.length > 8192) return null;
  if (typeof exp !== 'number' || !Number.isFinite(exp)) return null;
  // JWT の exp (秒) でも Date.now() (ミリ秒) でも受ける
  return { token, exp: exp < 1e12 ? exp * 1000 : exp };
}

/**
 * リモートポインタ ({type:'cam_pointer', viewer_id, pointer:{t, x, y}}) を検める。正しければ {viewerId, pointer}、違えば null。
 * 中身の解釈 (知らない t・範囲外) は host (crates/cam-pointer) がする。ここは形と大きさだけ見て、余分な欄は落とす
 */
export function parsePointerMessage(msg, sender) {
  if (!fromPwa(sender) || msg?.type !== 'cam_pointer') return null;
  const p = msg.pointer;
  if (typeof p?.t !== 'string' || !/^[a-z]{1,16}$/.test(p.t)) return null;
  const viewerId = typeof msg.viewer_id === 'string' && /^[\w:.-]{0,64}$/.test(msg.viewer_id) ? msg.viewer_id : '';
  const pointer = { t: p.t };
  for (const k of ['x', 'y']) {
    if (k in p) {
      if (typeof p[k] !== 'number' || !Number.isFinite(p[k])) return null;
      pointer[k] = p[k];
    }
  }
  return { viewerId, pointer };
}

/** 鍵の sub (`alarm:<fp>`。点呼の画面で照合を確かめる表示用で、署名は確かめない)。読めなければ '' */
export function tokenSub(token) {
  try {
    const b64 = token.split('.')[1].replace(/-/g, '+').replace(/_/g, '/');
    const sub = JSON.parse(atob(b64)).sub;
    return typeof sub === 'string' ? sub : '';
  } catch {
    return '';
  }
}

/** 状態を拡張の外へ出す前に RTSP の URL (資格情報を含みうる) を伏せる */
export const redactRtsp = (text) => text.replace(/rtsp:\/\/[^\s"]*/g, 'rtsp://…');

/** rtsp の接続先 → URL (資格情報は URL エンコード) */
export function rtspUrl({ host, port, path, username }, password) {
  const auth = username ? `${encodeURIComponent(username)}${password ? `:${encodeURIComponent(password)}` : ''}@` : '';
  const h = host.includes(':') ? `[${host}]` : host;
  const p = !path ? '' : path.startsWith('/') ? path : `/${path}`;
  return `rtsp://${auth}${h}${port ? `:${port}` : ''}${p}`;
}

/**
 * 担当カメラを全部引く (1 PC で複数のカメラ。並びは ingest の順 = 順位の順)。rank を返さない ingest なら 0 (= 順位を付けずに入る)。
 * RTSP の接続先が無いカメラは配らず、理由を skipped に入れる。
 * @returns {Promise<{cameras: {id, name, rank, rtsp: object}[], passwords: Record<string, string>, skipped: string[], reason: string}>}
 *   reason は配るカメラが 1 台も無いときの理由 (あれば '')
 * 通信の失敗・401/403 等は throw (呼び手は写しのまま配信を続ける)
 */
export async function fetchMine(apiUrl, token) {
  const res = await fetch(`${apiUrl}${MINE_PATH}`, {
    headers: { Authorization: `Bearer ${token}` },
    credentials: 'omit',
    cache: 'no-store',
  });
  if (!res.ok) throw new Error(`担当カメラの取得: HTTP ${res.status}`);
  return parseMine(await res.json());
}

/** `/cameras/mine` の応答 → 配るカメラ・パスワード (カメラ id ごと)・配らないカメラの理由 */
export function parseMine(body) {
  const list = Array.isArray(body?.cameras) ? body.cameras : [];
  const cameras = [];
  const passwords = {};
  const skipped = [];
  const seen = new Set();
  for (const c of list) {
    if (!c?.id || seen.has(String(c.id))) continue;
    const id = String(c.id);
    const name = String(c.name ?? c.id);
    const r = c.rtsp;
    if (!r?.host) {
      skipped.push(`${name}: RTSP の接続先が未設定です (録画の画面で入れてください)`);
      continue;
    }
    seen.add(id);
    const { password = '', ...rest } = r;
    const rtsp = { host: String(rest.host), port: Number(rest.port) || 0, path: String(rest.path ?? ''), username: String(rest.username ?? '') };
    const rank = Number.isInteger(c.rank) && c.rank >= 1 ? c.rank : 0;
    cameras.push({ id, name, rank, rtsp });
    passwords[id] = String(password ?? '');
  }
  const reason = cameras.length
    ? ''
    : skipped[0] ?? 'この端末の担当カメラがありません (カメラを配るときは録画の画面で端末を紐づけてください。画面共有のマウス操作は使えます)';
  return { cameras, passwords, skipped, reason };
}
