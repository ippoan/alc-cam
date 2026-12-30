# alc-cam

拠点のカメラ (Tapo C212 等の RTSP) を、**Chrome が動いている間ずっと** (拡張の background service worker が常時 cam-room に居て)
WebRTC (P2P) で見る側へ届ける。alc-gw (Go の常駐アプリ) を置かない拠点向けの、カメラ中継規約の 3 つ目の device 実装。

```
カメラ ─RTSP─▶ alc-cam-host (Rust, native messaging) ══WebRTC P2P (H.264 そのまま)══▶ 見る側
                     ▲ stdin/stdout                                                    (alc-app の TenkoCameraView)
                     │                                                                  ▲
      Chrome 拡張 (background service worker) ──WebSocket── cf-alc-signaling /cam-room/<カメラID> ──┘
                                              (SDP だけ。role=device&proto=2)
```

- 拡張は TCP を張れないので、RTSP と WebRTC は Rust の host が持つ。host はサービス常駐せず、拡張が native messaging で起動する。
  **映り始めを速くするため (v0.4.6〜)、担当カメラが決まっていて自分が配信中 (cam-room に入れて待機中でない) なら、見る人が居なくても
  host を起動してカメラの RTSP を張ったままにする**。見る人が 0 人になっても TEARDOWN せず、その人の PeerConnection だけ畳む。
  host を止めて TEARDOWN するのは「停止」・担当カメラの変更・待機への移行・Chrome の終了 (と service worker の停止) のときだけ。
  待機中・停止中・担当カメラ待ちの端末は host を起動せず、カメラに触らない。待機から配信に変わったら起動する
  (cam-room に入れてから 1.5 秒待つ: 同位・上位が配信中なら cam-room は受け入れてすぐ 4011 で閉じるため。見る人が来たら待たない)
- 配信の本体は拡張の background service worker (`extension/background.js`)。担当カメラが決まっていれば Chrome の起動と同時に cam-room に繋ぎ、
  パネルを開いていなくても、閉じても配信は続く。サイドパネルは状態の表示と「停止」だけ (やり取りは `chrome.storage`)
- 点呼の画面 (同じ PWA のメンテナンス) から、その端末の拡張の状態を読み、停止/開始・更新確認・担当カメラの取り直しができる (v0.4.2〜)。
  `{type:'cam_status'}` / `{type:'cam_control', action}` をパネルと同じ実装で受ける。形は [docs/extension-messages.md](docs/extension-messages.md)
- 拠点とカメラは手で入れない (v0.4.0〜)。点呼の PWA (`https://alc.ippoan.org`) が CoreS3 の署名で取った鍵
  (role `device-cam-host`、TTL 900 秒) を `chrome.runtime.sendMessage(拡張 ID, {type:'cam_host_token', token, exp})` で渡し
  (`externally_connectable`、送り主の origin も確かめる)、拡張がその鍵で auth-worker の
  `GET /device-data-proxy/api/cam-clips/cameras/mine` を呼んで担当カメラ全部の `id` (= 部屋の名前) と RTSP の接続先を受ける。
  鍵はメモリだけ (cam-room に `?token=` で付けて入る。鍵の更新では今の接続を切らず、次に繋ぐときに使う)。
  カメラの写し (パスワード以外) は `storage.local`、パスワードは `storage.session` (メモリ) に置くので、鍵が切れても・
  service worker が止まっても配信は続く。Chrome の再起動と拡張の読み込み直し (自己更新) では `storage.session` が消えるので、
  次に鍵が届くまで「パスワード待ち」で止まる。v0.3.0 の手入力の設定が残っていれば DB から引けるまではそれで配り、引けたら消す
- 常時接続の保ち方: 20 秒ごとに `{"type":"ping"}` ちょうどを送る (cam-room は `setWebSocketAutoResponse` で `{"type":"pong"}` を返し、DO は hibernate したまま)。
  この送受信が service worker も生かす。pong が 60 秒来なければ繋ぎ直し、切れたら 1s→60s のバックオフ。
  service worker が止まっても 30 秒ごとの alarm で起き直し、設定から繋ぎ直す (状態をメモリに頼らない)。Chrome 116 以降
  (WebSocket の送受信で worker が止められなくなるのは 116〜)。0.5.6 から拡張の下限は Chrome 109 (Windows 7 の最後の Chrome) だが、
  116 未満では画面共有のマウス操作 (`cam_pointer`) だけを使い、カメラ配信はしない (担当カメラがあっても繋がない。状態は普通の色で
  「カメラ配信は Chrome 116 以降です」)。サイドパネルが無い Chrome ではアイコンで同じ画面をポップアップで出す
- 配信担当の順位 (v0.4.3〜): 同じカメラを複数の拠点 PC が担当するとき、`/cameras/mine` の `rank` (1 = 主。録画の画面の「配信担当 (順位)」) を
  cam-room に `?rank=N` で付けて入る。上位か同位の端末が配信中なら cam-room が受け入れてすぐ 4011 で閉じ、上位の端末が来れば今の接続を 4010 で切る。
  どちらも「待機中」になり、30〜60 秒 (乱数) おきに入り直す (上位が落ちていれば入れる = 引き継ぐ)。パネルと点呼の画面の状態に順位と待機が出る
- **1 台の拠点 PC で複数のカメラを配れる (0.5.0〜)**。`/cameras/mine` に並んだカメラごとに、cam-room の接続 1 本と host 1 プロセス
  (= RTSP 1 本) を持つ (host は 1 プロセス 1 カメラのまま)。担当カメラが増減しても、変わったカメラだけ繋ぎ直し、他のカメラの見る人は切らない。
  NVR (IDIS 等) のように 1 つの host:port でチャンネルをパス (`/trackID=<n>`) で分けるカメラも、カメラごとに 1 行登録すれば同時に配れる
  (host の排他の印はパスまで含める。`host/src/lock.rs`)。更新の確認と exe の入れ替えは 1 つの host がやり、他の host は次に起動し直したときに
  新しい exe で動く。拡張の入れ替えで読み込み直すときは全部のカメラが一度切れる。上り帯域はカメラごとの人数 × ストリームの合計
- シグナリングは `cf-alc-signaling` の `/cam-room` を使う。部屋の名前は `alc_api.cameras.id` (担当カメラの id)。見る側は既存の alc-app のまま
- **1 台のカメラを最大 4 人が同時に見られる** (cam-room v2。DO が見る人ごとに `viewer_id` を付ける)。
  RTSP はカメラにつき 1 本 (見る人の数によらない)。映像は見る人ごとの PeerConnection へ複製する。host は直近の GOP
  (先頭は SPS/PPS 付きの IDR) を見る人が居なくても持ち続け、来た人には繋がった瞬間にそれを流す (カメラへの接続も次の IDR も待たない)。
  RTSP が切れたら (カメラの再起動・LAN の瞬断) 1 秒〜60 秒の指数バックオフで張り直し、見ている人の PeerConnection はそのまま次の IDR から流し直す。
  service worker が止まって起き直すと host も起動し直すが、前の host が TEARDOWN を書き終えるまで次の host は RTSP を張らない
  (一時フォルダのカメラごとの印のファイルの排他ロック、`host/src/lock.rs`)。
  上り帯域は 人数 × stream2。v2 に対応していない cam-room (古い DO) でも 1 人なら今までどおり映る
- 映像は Cloudflare を通らない (DO が中継するのは SDP の数通だけで、hibernation が効く)
- 規約: ippoan/alc-gw の `docs/camera-relay-convention.md`。拡張と host の間は [docs/host-protocol.md](docs/host-protocol.md)

## 構成

| パス | 中身 |
|---|---|
| `host/` | `alc-cam-host` (str0m で WebRTC、暗号は pure Rust)。`hub.rs` が見る人への複製、`update.rs` が host と拡張の自己更新 |
| `scripts/` | Release に付ける物 (host・拡張の zip・`alc-cam.json`・`alc-cam.msi`) を作る `pack-release.ps1`。MSI は `alc-cam.wxs` + `build-msi.ps1`、検査は `check-msi.ps1` |
| `crates/cam-rtsp/` | RTSP (Digest・TCP interleaved) → H.264 Annex B と音声 (AAC / G.711)。I/O を持たない |
| `extension/` | 拠点側の Chrome 拡張 (MV3)。配信は `background.js` (service worker)、`lib/config.js` が鍵の受け取りと担当カメラの取得、`panel.*` は状態表示。ID は `key` で `icmmpdjddlphkbokdalofdjpkcgfiggd` に固定 |
| `host/src/phone_tenko.rs`・`extension/lib/phone-tenko.js` | 携帯で点呼のビーコンと受信 (BLE、0.5.28〜)。カメラの配信とは別の host のプロセス。`docs/host-protocol.md` の「携帯で点呼のビーコン」 |
| `host/src/flash.rs` | USB の端末 (Station C6) のファームの書き直し (復旧、0.5.30〜)。espflash の部品で書く。`docs/extension-messages.md` の `flash_device` |
| `host/src/win_log.rs` | Windows の System ログの、USB・電源・起動・ドライバ・ネットワークの行を読む (0.5.33〜)。`docs/extension-messages.md` の `windows_log_read` |
| `host/src/usb_ports.rs` | つながっている COM ポートと USB の機械を、VID/PID と問題の番号つきで並べる (0.5.34〜)。`docs/extension-messages.md` の `usb_ports` |
| `host/src/diag.rs` | USB の端末の診断 (0.5.30〜)。再起動させて、版・NFC・血圧計の登録・異常な再起動をまとめる |
| `extension/lib/recover.js`・`extension/flashing.*` | パネルの「Station C6 を復旧」と「診断」(0.5.30〜)。点呼の画面を退かして動かし、終わったら戻す |
| `test/` | 偽カメラ・cam-room のローカル版・見る側のページと、それらを通す `e2e.mjs` |
| `crates/cam-sd/` | カメラの SD 録画の一覧・取り出し・時刻の扱い (I/O を持たない) |
| `crates/cam-mp4/` | MP4 を再エンコードせずに切ってつなぐ (moov を読み、出力の頭と写す区間を返す。I/O を持たない) |
| `crates/cam-ptz/` | 首振り (パン・チルト・プリセット) の命令の交通整理と CGI (HTTP Digest) の組み立て (I/O を持たない)。見る側とはデータチャネル `ptz` |
| `crates/cam-audio/` | 音声: カメラの AAC → PCMU (聞く)、見る側の PCMU → AAC (`audio/transmit.cgi` へ話す)、通話の順番 (1 人だけ・後から押した人が優先)。I/O を持たない。`docs/host-protocol.md` の「音声」 |
| `crates/cam-pointer/` | 画面共有のマウス: `pointer` の解析・黒帯の補正 (見る側の式の正本)・割合 → 画面座標・30Hz の間引き・送り手ごとの色 (I/O を持たない)。カーソルを動かし押すのは `host/src/pointer.rs` (Windows だけ)。`docs/host-protocol.md` の「画面共有のマウス」 |
| `crates/cam-idis/` | IDIS の NVR (DirectIP、TCP 8016) の録画一覧・取り出し・MP4 への書き出し (ソケットとファイルは持たない)。host の `idis.rs` が使う。`docs/host-protocol.md` の「IDIS の NVR の録画」 |
| `ingest/` | SD 録画の時間指定の切り出しを R2 に置く Worker `alc-cam-sd-ingest` (wasm32、別 workspace) |

## 拠点 PC への入れ方 (Windows)

**初回の 1 回だけ手で入れる (管理者権限は要らない)。以後は GitHub の Release を出すだけで、host も拡張も拠点 PC で勝手に新しくなる。**

### 初回

拠点で Chrome を使う Windows のユーザーで行う。

1. 最新 Release の `alc-cam.msi` (32 ビットの Windows (Windows 7 の PC 等) は `alc-cam-x86.msi`、0.5.5〜) をダブルクリックして入れる (Chrome は閉じておく)。host を `%LOCALAPPDATA%\alc-cam\alc-cam-host.exe` に置いて
   `HKCU` に native messaging として登録し、拡張を `%LOCALAPPDATA%\alc-cam\extension` に置く。最後の画面に次の 2・3 の手順と
   拡張のフォルダの実際のパス (欄から選んでコピーできる) が出て、「フォルダを開く」(既定 ON) のまま [完了] を押すとそのフォルダが開く
2. 以前に別の場所 (zip を展開したフォルダ等) から拡張を読み込んでいた PC は、`chrome://extensions` で「alc-cam 拠点中継」を
   **削除** する (そこは自動で更新されない)
3. `chrome://extensions` → 右上の「デベロッパー モード」を ON → 開いたフォルダ (`extension`) を `chrome://extensions` の画面へ
   ドラッグ&ドロップ (または「パッケージ化されていない拡張機能を読み込む」で最後の画面のパスを貼る)。ID が `icmmpdjddlphkbokdalofdjpkcgfiggd` であること。
   **デベロッパー モードは以後も OFF に戻さない** (OFF のまま拡張が読み込み直すと、Chrome が拡張を無効にする)
4. 録画の画面でこの拠点のカメラ (RTSP の接続先 = stream2) にこの PC の CoreS3 の鍵を紐づけておき、この Chrome で点呼の画面
   (alc.ippoan.org) を開く。鍵が届くと配信が始まり、サイドパネルの「担当カメラ」にカメラ名が出る (以後は Chrome と点呼の画面を
   開くだけで繋ぐ)。パネルは閉じてよい。止めるときはパネルの「停止」

見る側は alc-app の拠点カメラ画面で同じカメラを開く。外すとき: 「アプリ」の一覧から「alc-cam 拠点中継」をアンインストール (host の登録と `%LOCALAPPDATA%\alc-cam` を丸ごと消す) のあと `chrome://extensions` で削除。

### MSI と自己更新の両立

MSI (`scripts/alc-cam.wxs`、WiX 5.0.2 で perUser) は入れた後のファイルを host の自己更新に任せる。Windows Installer の修復で古い版に戻さないために:

- exe と拡張の部品は `NeverOverwrite`。KeyPath は「その版の MSI で入れた」印の `HKCU\Software\ippoan\alc-cam\Installed` の値
  (名前に版を含む)。修復 (`msiexec /f`、.msi の右クリックの「修復」) は印があるので入れ直さない = host が書き換えた版のまま。
  ファイルが KeyPath ではないので、中身が変わっても Windows Installer は壊れたと見なさない
- 自動修復の入口を作らない: ショートカット・広告 (advertise) なし、「アプリと機能」に修復・変更を出さない (`ARPNOREPAIR`・`ARPNOMODIFY`)。
  native messaging の登録と manifest の JSON の部品だけは普通の部品 (自己更新は触らないので修復で直ってよい)
- 新しい版の MSI は `MajorUpgrade` で前の版を丸ごと外してから入れる (印の名前が変わるので NeverOverwrite でも入る)。
  host が MSI より新しい版に自己更新していても MSI の版に戻るが、次の更新確認で Release の版に上がり直す。
  古い版の MSI は「新しい版が入っています」で止まる。同じ版の MSI をもう一度入れても何もしない
- アンインストールは `util:RemoveFolderEx` で `%LOCALAPPDATA%\alc-cam` を丸ごと消す (自己更新の `.old`・`.new-*`・`extension.old-*` も)

CI (`windows` job) の `scripts/check-msi.ps1` が、表 (ファイル・HKCU・perUser・NeverOverwrite・ショートカットなし) を読んだあと
runner のユーザーに入れ、自己更新の書き換えを真似て `msiexec /fa` しても戻らない・版を 1 つ上げた MSI で上がって残りが消える・
古い MSI では下がらない・外すと全部消える、を確かめる。

### 以後の更新 (Release を出すだけ)

拡張が 6 時間ごと (Chrome の起動から 10 分後が最初) とパネルの「今すぐ確認」で host に `update_check` を送る
(配信中なら動いている host へ。停止・待機・担当カメラ待ちで host が動いていなければ確認のためだけに起動して、答えが来たら止める)。host は最新 Release の `alc-cam.json`
(`{"version","host_sha256","extension_sha256"}`) を見て、

- **host**: 自分より新しければその版の `alc-cam-host.exe` を落とし、SHA256 が合えば実行中の exe を `.old` に退けて置き換える。
  配信中の host は見る人が居なくても動き続けるので、入れ替えたら**見る人が居ないときに** `restart` を拡張へ送り、TEARDOWN して終わる。
  拡張は待たずに起動し直し、新しい exe で RTSP を張り直す (見る人が居る間は待つ)
- **拡張**: `%LOCALAPPDATA%\alc-cam\extension\manifest.json` より新しければ `alc-cam-extension.zip` を落として SHA256 を確かめ、
  隣の一時フォルダに展開して manifest の版と key (= 拡張 ID) を確かめてから、フォルダごと rename で入れ替える。
  **見る人が居る間は入れ替えない** (後回しにし、見る人が 0 人になったところで host が入れる。0.4.9〜)。
  見る側の「強制で切り替える」(`force`) は見る人が居ても入れ替え、host も起動し直す (見ている映像は一度切れる)。
  拡張はディスクの manifest.json の版が動いている版と違えば `chrome.runtime.reload()` で読み込み直す
- **拡張の manifest** (0.5.21〜): 配る zip は 1 つで、host がその PC の Chrome の版に合わせる。114 未満 (Windows 7 の Chrome 109) は
  サイドパネルを知らず chrome://extensions に注意を出すので、`sidePanel` の権限と `side_panel` を除く (画面は吹き出しで出る)。114 以降なら
  そのまま、除いた後に Chrome が上がったら元に戻す。SHA256 は配っている zip のまま照合し、その後で書き換える。版が同じでも確認のたびに見て、
  違うときだけ書き換え、拡張が 1 回だけ読み込み直す。Chrome の版は拡張が `update_check` に付け、分からなければ触らない

どこで失敗しても今の版のまま動く (2 つ目の rename が失敗したら 1 つ目を戻す)。出る先は github.com と `*.githubusercontent.com` の https だけ
(redirect 先も確かめる)。パネルの「host 更新」に拡張と host の版と結果が出る。

CI は Windows の host を 64 ビット (`host-x64` job) と 32 ビット・Windows 7 (`host-win7` job) で同時に作り、`windows` job がまとめて
MSI を作って検査する。host は、PR と main では `ci` プロファイル (LTO なし・`codegen-units = 16`) で作り、タグ (Release) だけ `release`
(LTO・`codegen-units = 1` で小さく) で作る。キャッシュは rust-cache (キーに profile) と、32 ビット・Windows 7 向けの
`target-win7` (nightly の build-std の出力。target/ の外に分けて置く: 中に置くと std の build script を rust-cache が掃除で消し、
毎回 std から作り直しになる)、それに nightly そのもの。nightly は
`ci.yml` の `NIGHTLY` で日付に固定している (入れ直すと std の元のファイルの時刻が変わり、全部作り直すため。上げるときはそこだけ変える)。PR で保存したキャッシュは
その PR の中でしか使えず、他の PR が使えるのは main の CI が保存した物だけ (merge 後の main の CI が終わってから効く)。

版を上げるとき: `host/Cargo.toml` と `extension/manifest.json` の `version` を揃えて上げ、merge 後に `v<版>` のタグを手で打つ
(GITHUB_TOKEN で打ったタグは workflow を起動しない)。タグの CI (`windows` job) が `scripts/pack-release.ps1` で
`alc-cam-host.exe`・`alc-cam-extension.zip`・`alc-cam.json` と初回用の `alc-cam.msi` を作り、Release に付ける。
32 ビット・Windows 7 向けに `alc-cam-host-x86.exe` (tier 3 の `i686-win7-windows-msvc` を nightly の build-std で作る) と `alc-cam-x86.msi` も付ける (0.5.5〜)。
32 ビットの host は自己更新で `alc-cam-host-x86.exe` を落とす (`alc-cam.json` の `host_x86_sha256`)。
拡張と host は別々の時点で入れ替わることがあるので、メッセージは後方互換に保つ (知らない `type` は双方とも捨てる)。

Chrome のポリシー (`ExtensionSettings` の force_installed + CRX) で配る方式は採らない: Windows の Chrome が Web Store 外の拡張を
force_installed するのは AD / Entra 参加か Chrome Enterprise Core 登録の PC だけで、拠点の PC では `[BLOCKED]` になるため。

## SD 録画の時間指定の切り出し (ingest/)

カメラの SD の録画 (約 4 分・約 100MB ごとの MP4) から、指定した時間帯を 1 本の MP4 にして R2 に置く
Worker `alc-cam-sd-ingest`。再エンコードはしない。

```
auth-worker (/api/cam-clips/) ─Service Binding─▶ alc-cam-sd-ingest ─Workers VPC (HTTP, ohishi-data の Tunnel)─▶ カメラの管理画面 (Digest)
                                     ├▶ R2 alc-cam-recordings/<カメラ名>/<種類>/<YYYYMMDD>/<HH>/<元ファイル>.mp4  (元ファイルの置き場)
                                     └▶ R2 alc-cam-recordings/clips/<カメラ名>/<開始>_<終了>.mp4             (切り出した 1 本)
```

```
POST /api/cam-clips/clips   {"from": "2026-10-23T12:58:00+09:00", "to": "2026-10-23T12:59:30+09:00"}
→ 201 {"key": "clips/TS-NS320W-55/20261023T125800_20261023T125930.mp4", "size": …,
       "actual_from": "2026-10-23T12:57:58.257+09:00", "actual_to": "…", "sources": [元ファイル…], "reused": false}
GET  /api/cam-clips/clips/TS-NS320W-55/20261023T125800_20261023T125930.mp4   (Range 対応 = シークできる)
```

- 時刻は ISO 8601。時差が無ければ JST。1 回 120 分まで (`MAX_CLIP_SECS`)。同じ時間帯は作り直さず 200 で返す
- 映像の頭は、時間帯の頭の直前のキーフレーム (約 2 秒おき) に寄る → `actual_from` が少し前になる
- 元ファイルの映像は 240 秒の区切りに対して約 238 秒しか無く、つなぎ目の約 1.7 秒の抜けは詰まる
- 手順: 重なる元ファイルを SD の一覧 (`camera-cgi/admin/sdcard.cgi`) で探し、R2 に無ければカメラから
  (`/action/stream?subject=recdownload`、パスに `/mnt/mmc`) 丸ごと取って置く → R2 の範囲読み出しで末尾の
  moov を読む → `crates/cam-mp4` で切ってつなぐ計画を立て → 16MiB ずつ R2 のマルチパートに写す
- カメラの宛先 (VPC Service の binding 名)・ユーザー名・パスワード (暗号化) は DB `alc_api.cameras` の `rec_*` 列に持ち、
  暗号の鍵は Secrets Store に置く。repo には無い
- 外から直接は届かない (workers_dev / route なし)。auth-worker の振り分け表 `ALC_BINDING_ROUTES` から届き、
  JWT の検証は auth-worker が済ませる。Worker は付け直された `X-User-Role` が `admin` か、`X-Tenant-ID` が
  `CAM_TENANT_ID` (カメラの持ち主。空なら確かめない) と同じかだけを見て、外れたら 403

手元での確認は `ingest/README.md` の `wrangler dev --env local` の節を見る。

wrangler 4.58 では手元の dev から VPC に繋がらない (preview セッションの作成が 400)。
手元の dev から本物の R2 (`remote = true`) へ 100MB を流すと途中で切れるので、R2 は手元の模擬で確かめる。
手元のファイルだけで切り出しを試すなら `cargo run -p cam-mp4 --example clip -- 出力 from_ms to_ms start_ms:入力…`。

## 録画を見る・MP4 で保存する (管理者の画面から。0.5.11〜)

管理者 (と運行管理者) の画面の **カメラ一覧のタイル** から、拠点のカメラの録画をその場で見て、範囲を選んで MP4 で手元の PC に保存できる。
映像も MP4 も、ライブと同じ WebRTC (拠点 PC の host → 管理者のブラウザ、P2P) で届く。サーバーは通らない。

| 録画の置き場 | 見分け方 | タイルのボタン | 実機で確認 |
|---|---|---|---|
| IDIS の NVR (RAY_DR_2208P) | RTSP の path が `trackID=N` | 「録画を見る (CHn)」 | 本社 honsha-1 (再生・保存) |
| カメラの SD (TS-NS320W 系) | 管理画面 (port 80) の `sdcard.cgi` が読める | 「録画を見る (SD)」 | 本社 |
| カメラの SD (TS-NA230WP 系) | 同上 (種類のフォルダ `Event`、本体は `playmp4.cgi`) | 「録画を見る (SD)」 | 本社 honsha-kyuyu (再生・保存) |

- **見る**: 日を選ぶと 0〜23 時の録画の有無とシークバー (録画のある時間に色)。時を押す・時刻を入れる・シークバーを離すとそこから再生し、
  ±1 分で飛べる。切り替わるのは自分の分の映像だけ (同じカメラを見ている他の人はライブのまま)。「ライブに戻る」で戻す
- **保存**: 「範囲を選んで MP4 で保存…」で窓を開き、開始・終了のシークバー (再生しながら「再生位置を開始に / 終了に」で印) で選ぶ。
  1 回 2 時間まで。再エンコードなし (SD は音も入る)
- 資格情報は登録済みのカメラの RTSP の設定をそのまま使う (NVR の DirectIP・カメラの管理画面も同じアカウント)。拠点 PC での設定は要らない
- SD は 1 本 (約 4 分・約 100MB) を丸ごと落としてから読むので、最初の映像まで少しかかる (その間はくるくると「読み込んでいます」)
- カメラは答えたのに SD が読めないときは、タイルに「録画: 使えません (理由)」が出る (ログインできない・フォルダの並びが違う等。試した名前も出る)
- Windows 7 向けの 32 ビット host には入れない
- 形と中身は [docs/host-protocol.md](docs/host-protocol.md) の「録画の再生」「録画の取り出し」「TS-NS320W 系の SD 録画」

### 拠点 PC での取り出し (IDIS、0.5.8〜)

先に作った口として、拠点 PC のサイドパネルの「IDIS 録画の取り出し」と、点呼の画面 (alc-app) の「録画データの取り出し」タブも残っている
(MP4 は**その拠点 PC** の `%USERPROFILE%\Videos\IDIS` に保存される)。担当カメラに NVR のチャンネルが無い PC で使うときだけ、
コマンドプロンプトで設定する (`idis.json`。パスワードは SHA-256 で持つ):

```bat
set IDIS_PASSWORD=<NVR のパスワード>
"%LOCALAPPDATA%\alc-cam\alc-cam-host.exe" idis-setup <NVR の IP>
"%LOCALAPPDATA%\alc-cam\alc-cam-host.exe" idis-list
"%LOCALAPPDATA%\alc-cam\alc-cam-host.exe" idis-fetch 1 "2026-12-10 12:00:00" "2026-12-10 12:01:00"
```

**ログインはパスワードの SHA-256 を平文で送る。8016 番を社内 LAN の外に出さない。** 実機なしの確かめ方は下の「開発」。

## 開発

```bash
cargo test --workspace
cargo build -p alc-cam-host
cd test && npm install && npx playwright-core install chromium
node make-fixture.mjs   # 偽カメラの H.264 を作る (branded Chrome の WebCodecs を使う)
node e2e.mjs            # 偽カメラ → host → 拡張 → cam-room → 見る側 を通す
node e2e-priority.mjs   # 拠点 PC 2 台 (rank 1 / 2) で待機・引き継ぎ・1 位への戻り

# IDIS: 偽の NVR (パスワード secret) を立てて host の idis-* を通す
cargo run -p cam-idis --example fake_nvr -- 127.0.0.1:18016 &
IDIS_NVR=127.0.0.1:18016 IDIS_PASSWORD=secret target/debug/alc-cam-host idis-fetch 1 "2026-12-10 11:59:00" "2026-12-10 14:30:00"
```

`e2e-priority.mjs` が確かめること: 1 位が配信し 2 位は待機 (状態に順位と待機) / 見る人が居なくても 1 位は RTSP を 1 本張り、
待機中の 2 位は入り直し (開いてすぐ 4011) を挟んでも host を起動せず RTSP を張らない / 待機は入り直しても見る人の接続を揺らさない /
1 位を停止すると 1 位は TEARDOWN し、2 位が入り直して引き継いで RTSP を張り、見る人に映る / 1 位を開始すると 2 位を 4010 で切って 1 位に戻り、
見る人に再び映り、2 位は待機に戻って TEARDOWN する (RTSP は通しで同時に 1 本。2 台を同じ機械で動かすので、host の印でも 1 本に絞られる)。

`e2e.mjs` が確かめること: 拠点もカメラも決まらないうちは繋がない / v0.3.0 の手入力の設定が残っていればそれで繋ぐ /
偽の点呼の PWA (`https://alc.ippoan.org` を route で差し替え) が渡す鍵で偽の `/cameras/mine` を引き、担当カメラの部屋に `?token=` 付きで入る
(他の origin には `sendMessage` が生えない・0 台なら理由を出して待つ・ディスクにパスワードも鍵も手入力の URL も残らない・
URL に入れると壊れる文字のパスワードが通る) / 鍵の更新では繋ぎ直さない / 「停止」でカメラへ TEARDOWN し host も止まる /
パネルを開かずに cam-room に繋ぎ、**配信中なら見る人が居なくても RTSP を 1 本張っている** (張り直さない) /
**見る人が居ない状態から来た人に待たずに映る** (cam-room に入ってから最初のフレームまで 1 秒未満。偽カメラは本物に寄せて
RTSP の手順に 1.5 秒かかり、映像は生放送の途中から流す (最初の IDR まで最大 2 秒)。測る見る人は STUN なしで ICE の収集を待たない。
手元ではこの版 0.17〜0.24 秒、前の版 (見る人が来てから RTSP を張る) 1.7〜2.7 秒) /
Digest 認証 / 見る側で H.264 がデコードされる / 2 人目が途中から入っても映り、そのあいだ RTSP は 1 本 /
片方が離れてももう片方は流れ続ける / **最後の 1 人が離れても TEARDOWN せず、host も同じプロセスのまま** / 誰も居ない状態からの入り直しも待たずに映る /
**偽カメラを落として 3 秒後に戻すと、同じ host が RTSP を張り直し、見ている人に offer し直さずにまた映る** /
パネルの状態表示と、パネルを閉じても映り続けること / keepalive の ping が `{"type":"ping"}` ちょうど /
service worker を CDP で止めても起き直して (鍵無しで) 写しから繋ぎ直し、見ている人に再び映る。**その間 host のプロセスは 1 つまで、RTSP も 1 本まで** /
DB の担当カメラが変わったら次の鍵で繋ぎ直す (v1 の部屋でも 1 人なら映る) /
配信中の「今すぐ確認」は動いている host が答え、host はそのまま (Linux の host は入れ替えないので unsupported) /
ディスクの拡張の manifest.json の版が上がっていたら確認の答えで読み込み直し、パスワード待ちを経て次の鍵で cam-room に繋ぎ直す (拡張は写しを読み込み、デベロッパー モードは ON) /
「停止」で cam-room から抜け、TEARDOWN して host も止まる / 停止中の「今すぐ確認」は確認のためだけに host を起こし (RTSP は張らない)、答えがパネルに出て host が止まる /
RTSP は通しで同時に 1 本まで。`signaling.mjs` は cam-room の v2 (と `v1Sites` に入れた部屋の v1)、配信担当の順位 (4010 / 4011)、
keepalive の自動応答 (完全一致の ping にだけ pong) を写している。

## 未確認・未対応

- Windows のログ (0.5.33〜): Windows 7・10 の実機で読めるか、説明の文が引けるかは未確認。USB の行が無くても、USB が止まっていないとは言えない (`docs/host-protocol.md` の「Windows のログ」)
- つながっている機械の一覧 (0.5.34〜): Windows 7・10 の実機では未確認。問題 0 でも、機械が固まっていないとは言えない (`docs/host-protocol.md` の「つながっている機械」)
- 録画: 管理者の画面からの再生・保存は、本社の IDIS の NVR と TS-NA230WP で実機で確認した (2026-12-11)。TS-NS320W の保存
  (503 の直し、0.5.14〜) と、拠点 PC 側の取り出し (サイドパネル・点呼の画面のタブ) は実機で未確認。SD の録画は書き込み途中の 4 分は見られない

- Windows の実機 (alc-cam.msi の画面と Chrome を開いたままの上書き、host.exe、host の exe と拡張のフォルダの入れ替え。Chrome が読み込んでいるフォルダを rename できるか)。
  入れ替えの手順は `host/src/update.rs` の単体テスト、拡張の読み込み直しは e2e、GitHub の redirect の辿り方は
  `cargo test -p alc-cam-host -- --ignored real_github` で確かめたビルドは CI の windows-latest で行う (この repo の Linux 環境に MinGW が無い)
- 本物の C212 と、拠点の外 (NAT 越し) からの視聴。TURN は無いので、対称型 NAT 同士では繋がらない (規約 v1 と同じ)
- device の認証: 拡張は `?token=` を付けるが、検証 (role `device-cam-host` の introspect) は cf-alc-signaling 側で移行期間は無しも通す。
  必須化の後は、鍵の無い繋ぎ直し (service worker の起き直し) は次の鍵が届くまで入れない
- 本物の `/cameras/mine` と点呼の PWA からの鍵 (e2e は偽物)。v0.3.0 → v0.4.0 の自己更新で `host_permissions` /
  `externally_connectable` が増えた manifest を、パッケージ化されていない拡張の読み込み直しが黙って受け入れるか (Windows の実機)
- 音声
