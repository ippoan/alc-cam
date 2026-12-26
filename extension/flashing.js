// 端末を書いている・診断している間、点呼の画面の代わりに出すページ (lib/recover.js)。動いていなければ (終わった・失敗した・後から開かれた) 元の画面へ戻る
import { RECOVER_KEY } from './lib/settings.js';

function check(job) {
  if (job?.state !== 'running') return history.back();
  document.getElementById('what').textContent = document.title = job.kind === 'diag' ? '端末を診断しています' : '端末を書き直しています';
}
chrome.storage.onChanged.addListener((c, area) => area === 'session' && c[RECOVER_KEY] && check(c[RECOVER_KEY].newValue));
check((await chrome.storage.session.get(RECOVER_KEY))[RECOVER_KEY]);
