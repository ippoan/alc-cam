// native messaging の alc-cam-host (Rust)。background が配信中 (担当カメラあり・待機中でない) の間 connectNative で
// 起動したままにし、停止・担当カメラの変更・待機への移行で port を切る (または service worker が止まる・Chrome が終わる) と
// host の stdin が閉じ、host はカメラへ TEARDOWN してから終了する。
// 落ちたら 1s→30s で起動し直す。host が `restart` (自己更新した exe で起動し直す) を言ってから終わったときは待たずに起動し直す。
// メッセージは docs/host-protocol.md の表のとおり。

export const HOST_NAME = 'org.ippoan.alc_cam_host';
const RETRY_MAX_MS = 30_000;

export class Host {
  /**
   * @param {{config: object,
   *          onMessage: (msg: {type: string, [k: string]: unknown}) => void,
   *          onDown: (reason: string, expected: boolean) => void}} opts
   */
  constructor(opts) {
    this.opts = opts;
    this.port = null;
    this.stopped = false;
    this.retry = 1000;
    this.timer = null;
    /** host が `restart` を言った (この後の終了は落ちたのではない) */
    this.restarting = false;
  }

  start() {
    this.stopped = false;
    this.connect();
  }

  connect() {
    if (this.stopped) return;
    const port = chrome.runtime.connectNative(HOST_NAME);
    this.port = port;
    this.restarting = false;
    port.onMessage.addListener((msg) => {
      this.retry = 1000;
      if (msg.type === 'restart') this.restarting = true;
      this.opts.onMessage(msg);
    });
    port.onDisconnect.addListener(() => {
      if (this.port !== port) return;
      this.port = null;
      // 未インストール・起動失敗・異常終了のどれもここに来る。文言は Chrome のものをそのまま出す
      const reason = chrome.runtime.lastError?.message ?? 'host が終了しました';
      const expected = this.restarting;
      this.opts.onDown(reason, expected);
      if (this.stopped) return;
      const wait = expected ? 0 : this.retry;
      if (!expected) this.retry = Math.min(this.retry * 2, RETRY_MAX_MS);
      this.timer = setTimeout(() => this.connect(), wait);
    });
    port.postMessage({ type: 'config', ...this.opts.config });
  }

  send(msg) {
    this.port?.postMessage(msg);
  }

  stop() {
    this.stopped = true;
    clearTimeout(this.timer);
    const port = this.port;
    this.port = null;
    port?.disconnect();
  }
}
