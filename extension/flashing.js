// 端末を書いている間、点呼の画面の代わりに出すページ (lib/recover.js)。書いていなければ (終わった・失敗した・後から開かれた) 元の画面へ戻る
import { RECOVER_KEY } from './lib/settings.js';

const check = (job) => job?.state !== 'running' && history.back();
chrome.storage.onChanged.addListener((c, area) => area === 'session' && c[RECOVER_KEY] && check(c[RECOVER_KEY].newValue));
check((await chrome.storage.session.get(RECOVER_KEY))[RECOVER_KEY]);
