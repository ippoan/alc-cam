// 設定 (chrome.storage.local) と状態 (chrome.storage.session) の置き場。background と panel で共有する。
// 拠点 ID と RTSP の接続先は手で入れない: 点呼の PWA から受けた鍵で DB (担当カメラ) から引く (lib/config.js)。
// local に置くのは繋ぎ先の既定値の上書き (画面は無い。e2e と開発用)・パネルの「停止」・担当カメラの写し (パスワード以外)。
// RTSP のパスワードは session (メモリだけ、ディスクに書かない) に置き、service worker が止まっても Chrome が動いている間は残す。
// 鍵 (device JWT) はどこにも書かない (background のメモリだけ)。
// 状態は background が書き、パネルが読む (service worker が止まっても、パネルを開き直しても残る)。

export const DEFAULTS = {
  signalingUrl: 'wss://alc-signaling.ippoan.org',
  // auth-worker。担当カメラは `${apiUrl}/device-data-proxy/api/cam-clips/cameras/mine` (device JWT の口)
  apiUrl: 'https://auth.ippoan.org',
  stun: 'stun.l.google.com:19302',
  // パネルの「停止」で false。既定は配信する (担当カメラが決まっていれば Chrome の起動と同時に繋ぐ)
  enabled: true,
  /**
   * 担当カメラの写し (並びは順位の順。1 PC で複数のカメラを配る、0.5.0〜)
   * @type {{id: string, name: string, rank?: number, rtsp: {host: string, port: number, path: string, username: string}}[]}
   */
  cameras: [],
  /** 0.4.x までの担当カメラ (1 台) の写し。cameras が空の間だけ読み、次に引けたら消す */
  camera: null,
  // 待機 (上位の端末が配信中) から入り直すまで (これ〜2 倍の乱数)。画面は無い上書き (e2e が短くする)
  standbyRetryMs: 30_000,
};

export const STATUS_KEY = 'status';
// パネルの「Station C6 を復旧」の途中経過と結果 (0.5.30〜、lib/recover.js)
export const RECOVER_KEY = 'recover';
// カメラ id → RTSP のパスワード (0.5.0〜)。0.4.x の 1 台ぶん (rtspPassword) は拡張の読み込み直しで session ごと消える
export const PASSWORDS_KEY = 'rtspPasswords';
export const LEGACY_PASSWORD_KEY = 'rtspPassword';
// v0.3.0 までの手入力 (rtspUrl はパスワードを含むのでディスクに残さない)。DB から引けたら消す
export const LEGACY_KEYS = ['siteId', 'rtspUrl'];

export async function loadSettings() {
  return { ...DEFAULTS, ...(await chrome.storage.local.get(Object.keys(DEFAULTS))) };
}

/** 「停止」/「開始」(パネルと点呼の画面の両方から)。background は storage.onChanged で繋ぎ直す */
export const setEnabled = (enabled) => chrome.storage.local.set({ enabled });
