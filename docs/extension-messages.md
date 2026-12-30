# 点呼の PWA → 拡張 のメッセージ

拡張 (`extension/background.js`) は `externally_connectable` で `https://alc.ippoan.org/*` のページからの
`chrome.runtime.sendMessage(拡張ID, message, callback)` だけを受ける。受けた側でも `sender.origin` が
`https://alc.ippoan.org` であることを確かめ、違えば `{ ok: false, error: 'origin' }` を返す
(他の origin のページには `chrome.runtime.sendMessage` 自体が生えない)。

拡張 ID は `icmmpdjddlphkbokdalofdjpkcgfiggd` (manifest の `key` で固定)。

| 送る | 返る | 版 |
|---|---|---|
| `{ type: 'cam_host_token', token, exp }` | `{ ok }` | 0.4.0〜 |
| `{ type: 'cam_status' }` | `{ ok: true, status }` | 0.4.2〜 |
| `{ type: 'cam_control', action }` | `{ ok, message, status }` | 0.4.2〜 |
| `{ type: 'cam_pointer', viewer_id, pointer }` | `{ ok, via }` | 0.5.2〜 |
| `{ type: 'cam_idis', action, ... }` | `{ ok, ... }` / `{ ok: false, error }` | 0.5.9〜 |
| `{ type: 'legacy_alc_read', dir }` | `{ ok: true, files, skipped }` / `{ ok: false, error }` | 0.5.18〜 |
| `{ type: 'legacy_alc_pick', dir }` | `{ ok: true, dir }` / `{ ok: false, error }` | 0.5.20〜 |
| `{ type: 'print_pdf', printer, pdf_base64, job_name, sides, fit, protocol }` | `{ ok: true }` / `{ ok: false, error }` | 0.5.22〜 (`sides` は 0.5.23〜、`fit` は 0.5.24〜、`protocol` は 0.5.26〜) |
| `{ type: 'printer_info', printer }` | `{ ok: true, model, formats }` / `{ ok: false, error }` | 0.5.27〜 |
| `{ type: 'flash_device', target, serial }` | `{ ok: true, serial }` / `{ ok: false, error, devices? }` | 0.5.30〜 |
| `{ type: 'phone_tenko_status' }` | `{ ok: true, supported, message }` / `{ ok: false, error }` | 0.5.28〜 |
| `{ type: 'windows_log_read', from_ms, to_ms }` | `{ ok: true, events, truncated }` / `{ ok: false, error }` | 0.5.33〜 |
| `{ type: 'usb_ports' }` | `{ ok: true, ports }` / `{ ok: false, error }` | 0.5.34〜 |

このほか、`chrome.runtime.connect(拡張ID, { name: 'phone-tenko' })` でつなぎ続ける口が 1 つある (0.5.28〜。下の「`phone-tenko`」)。

0.4.1 までの拡張は `cam_status` / `cam_control` に `{ ok: false }` を返す。拡張が無い・止まっているときは
callback で `chrome.runtime.lastError` が立つ (呼び手は「拡張が見つかりません」として扱う)。

## `cam_host_token`

点呼の PWA が CoreS3 の署名で取った cam-host の鍵 (role=device-cam-host、TTL 900 秒) を渡す。`exp` は秒でもミリ秒でもよい。
拡張は鍵をメモリにだけ持ち、担当カメラ (`/cameras/mine`) を引き直す。

## `cam_status`

サイドパネルと同じ状態。`[文言, class]` の組はパネルの表示そのまま (class は `ok` / `warn` / `''`)。

| key | 型 | 中身 |
|---|---|---|
| `version` | string | 拡張の版 |
| `hostVersion` | string | host の版 (起動したか更新の確認で分かったときだけ。他は `''`) |
| `enabled` | boolean | 「停止」していなければ true |
| `tokenLive` | boolean | 期限内の鍵を持っている |
| `tokenExp` | number | 鍵の期限 (ミリ秒、無ければ 0) |
| `tokenSub` | string | 鍵の sub (`alarm:<fp>`。照合の確認用。署名は確かめていない) |
| `assigned` | `{id, name}` \| null | 配る担当カメラ (cam-room の部屋 = id)。複数なら先頭 (最上位) のカメラ |
| `rank` | number | 担当カメラの配信の順位 (1 = 主。ingest の `/cameras/mine` の rank)。順位を知らなければ 0 (0.4.3〜) |
| `standby` | boolean | 上位か同位の端末が配信中で待機している (cam-room が 4011 / 4010 で閉じた。30〜60 秒おきに入り直す) (0.4.3〜) |
| `config` | `[文言, class]` | 担当カメラの表示 (取得の失敗・待ちの理由を含む) |
| `host` / `signal` / `camera` | `[文言, class]` | host・シグナリング (cam-room)・カメラ (RTSP) の状態 |
| `viewers` | `{ok, message}[]` | 見る人ごとの映像の状態 |
| `cameras` | `{id, name, rank, standby, host, signal, camera, viewers}[]` | 担当カメラ全部 (並びは順位の順。0.5.0〜)。各行の欄は上の同名の欄と同じ形。上の `assigned`・`rank`・`standby`・`host`・`signal`・`camera`・`viewers` は先頭のカメラのもの (0.4.x と同じ形)。0.4.x の拡張は返さない |
| `update` | `[文言, class]` | host 更新の表示 |
| `updateState` | string | 最後の更新確認の結果 (`checking` / `latest` / `installed` / `deferred` / `unsupported` / `error`、未確認は `''`) |
| `updateAt` | number | その時刻 (ミリ秒、未確認は 0) |
| `lastError` | `{message, at}` \| null | 直近のエラー (host の停止・cam-room の error・取得や更新の失敗) |

鍵の中身・RTSP のパスワード・RTSP の URL は返さない (文言に `rtsp://…` が混ざっても伏せる)。

## `cam_control`

`action` はパネルと同じ実装を呼ぶ。返事の `status` は操作の直後の `cam_status` と同じ形。

| `action` | すること |
|---|---|
| `stop` / `start` | パネルの「停止」/「開始」と同じ (storage.local の `enabled`)。Chrome を起動し直しても残る |
| `update_check` | パネルの「今すぐ確認」と同じ。結果は後から `updateState` / `updateAt` に出る |
| `refetch` | 今ある鍵で担当カメラ (`/cameras/mine`) を引き直す。鍵が無ければ `ok: false`。同じカメラなら繋ぎ直さない |

知らない `action` は `{ ok: false, error: 'unknown' }`。

## `cam_pointer` (0.5.2〜)

拠点 PC の画面共有を見ている管理者のマウス (host がこの PC の本物のカーソルを動かし、click で左クリックする。0.5.3〜)。管理者の画面 → 画面共有のデータチャネル → 拠点 PC の画面共有のアプリ →
(鍵と同じ道: 見えない iframe と BroadcastChannel) → 同じ PC の alc の画面 → この口、と中継されて来る。

```json
{ "type": "cam_pointer", "viewer_id": "admin-1", "pointer": { "t": "move", "x": 0.5, "y": 0.25 } }
```

- `pointer` の形は `docs/host-protocol.md` の「画面共有のマウス」 (`move` / `click` は `x`・`y` (0..1)、`hide`)。拡張は形と大きさだけ
  確かめ (`t` は英小文字 16 字まで・`x`・`y` は数)、余分な欄は落として host へ stdin の `pointer` で渡す。中身の解釈
  (知らない `t` を捨てる・範囲外を端に寄せる・30Hz に間引く) は host。形が違えば `{ ok: false, error: 'pointer' }`
- `viewer_id` は送り手ごとの id (英数字と `_:.-`、64 字まで。違えば `''`)。host が波紋の色を分けるのに使う
- 返事の `via`: `camera` = 配信中の host へ渡した / `pointer-host` = 配信中の host が無い (カメラの無い PC・停止中・待機中) ので、
  ポインタのためだけに host を起動して渡した。その host は RTSP を張らず、最後の 1 通から 10 秒で切る
- 呼び手は返事を待たずに送ってよい (move は最大 30Hz)
- 0.5.1 までの拡張は `{ ok: false, error: 'unknown' }` を返す (何も描かない)

## `cam_idis` (0.5.9〜)

この PC の host の設定 (`idis.json`) の IDIS の NVR から、録画の一覧を読み、指定したカメラと時間帯を MP4 にして**この PC に保存する**
(alc の画面の「録画データの取り出し」)。中身はパネルの「IDIS 録画の取り出し」と同じ (`extension/lib/idis.js` の `idisRequest`)。
NVR の接続先とパスワードは、拡張が担当カメラのうち NVR のチャンネル (RTSP の path が `trackID=N`) の RTSP の設定から作って host に渡す
(0.5.10〜。無ければ host の `idis.json`)。この口では受け渡ししない (PWA は持たない)。形は `docs/host-protocol.md` の「IDIS の NVR の録画」。

| `action` | ほかの欄 | 返事 |
|---|---|---|
| `list` | — | `{ ok, cameras, days: [{ date, cams }] }` (NVR に繋いで読むので数秒〜十数秒かかる) |
| `list_day` | `date` (`YYYY-MM-DD`) | `{ ok, date, cameras, hours }` (`hours[h]` は h 時に録画のあるカメラ。0 始まり = CH1) |
| `fetch` | `cam`, `from`, `to` (`YYYY-MM-DDTHH:MM[:SS]`、NVR の時計) | `{ ok, id }` (始めただけ。取り出し中なら `{ ok: false }`) |
| `status` | — | `{ ok, job }`。`job` は `{ id, cam, from, to, state: running / done / error, time, frames, bytes, path, first, last, gaps, message }` か `null` |
| `cancel` | — | `{ ok }` |

- 呼び手は `fetch` のあと `status` を 1 秒ごとに聞いて途中経過を出す (取り出しは拡張の service worker と host が続け、画面を閉じても止まらない)
- 失敗は `{ ok: false, error }` (設定が無い・NVR に繋がらない・ログインできない・録画が無い 等の文言)
- Windows 7 (サイドパネルの無い Chrome) では `{ ok: false, error: 'この PC (Windows 7) では…' }`。0.5.8 までの拡張は `{ ok: false, error: 'unknown' }`

## `legacy_alc_read` (0.5.18〜)

旧アルコール検知機の PC で、検知機が書いた測定の記録 (`<dir>/tdata/YYYYMMDD.dat`・`<dir>/tdata_old/YYYYMMDD.dat` と、0.5.19 から `<dir>/YYYYMMDD.dat`・`.datr`) の直近 7 日分を
読んで返す (Refs ippoan/alc-app#1114)。拡張はこのためだけに host を 1 回起動し、答えが来たら切る。ファイルはどこにも保存せず、呼び手の画面が表にして、見ている別の PC へ返す。
Chrome 109 (Windows 7)・担当カメラの無い PC でも使える。

```json
{ "ok": true,
  "files": [{ "folder": "tdata", "date": "20261219", "data": "<生のバイトの base64>" }],
  "skipped": [{ "folder": "tdata_old", "date": "20261218", "reason": "32KB を超えています" }] }
```

- `dir` は検知機の親フォルダか、日付のファイルが直接並ぶフォルダ (1〜500 文字の文字列。違えば host を起動せずに `{ ok: false, error }`)。
  ドライブ名か `\\` (共有フォルダ) から始まる形で指定する。フォルダが 2 つあれば、1 つずつ 2 回送る
- `folder` は `tdata` / `tdata_old` / `.` (`dir` の直下、0.5.19〜)。列の並びはフォルダごとに違いうるので、呼び手が見分ける。
  `.` では同じ日の `.dat` と `.datr` が両方在れば、`folder`・`date` の同じ 2 件になる (重なりは呼び手が畳む)
- `data` は Shift_JIS のファイルそのもの。読む範囲と `skipped` の決まりは `docs/host-protocol.md` の「旧アルコール検知機の記録」
- 要求を知らない 0.5.17 までの host には `{ ok: false, error: '…host を更新してください' }`。10 秒答えが無ければ `{ ok: false, error }`
  (共有フォルダの相手の PC が動いていないとき等)
- 0.5.17 までの拡張は `{ ok: false, error: 'unknown' }` を返す

## `legacy_alc_pick` (0.5.20〜)

`legacy_alc_read` に渡すフォルダを、この PC の Windows のフォルダ選択の窓で選んでもらう (場所の文字列が要るので、ブラウザの
`showDirectoryPicker` は使えない)。窓は host が最前面に出す。選ぶだけで、中は読まず、何も保存しない。

- `dir` は最初に開く場所 (500 文字まで。空・省略でよい)
- 選べば `{ ok: true, dir: '選んだ場所' }`、取り消しは `{ ok: true, dir: null }`。ネットワークの場所は `\\サーバー\共有\…` の形
- 窓は PC で 1 つだけ。開いている間の次の要求は `{ ok: false, error }`
- 4 分半選ばなければ窓を閉じて取り消しと同じ (`dir: null`)。呼び手の待ちは 5 分で足りる。5 分ちょうどにしないのは、Chrome が 1 件の処理が
  5 分を超えた service worker を止めるため
- 頼んだ画面のタブが閉じたら窓も閉じる (画面の読み込み直しでは閉じない)
- 0.5.19 までの拡張は `{ ok: false, error: 'unknown' }`、0.5.19 までの host は `{ ok: false, error: '…host を更新してください' }`

## `windows_log_read` (0.5.33〜)

この PC の Windows の System ログから、USB・電源・スリープ・起動・ドライバ・ネットワークの行だけを読んで返す (Refs ippoan/alc-app#1324)。
拡張はこのためだけに host を 1 回起動し、答えが来たら切る。どこにも保存しない。Chrome 109 (Windows 7)・担当カメラの無い PC でも使える。

```json
{ "ok": true,
  "events": [{ "at_ms": 1798541761000, "provider": "EventLog", "event_id": 6008, "level": 2, "message": "以前のシステム シャットダウンは…" }],
  "truncated": false }
```

- `from_ms`・`to_ms` は UTC のミリ秒の整数で、幅は 48 時間まで (違えば host を起動せずに `{ ok: false, error }`)。選べるのは期間だけで、
  ログの名前や送り元は指定できない
- `events` は新しい順。`level` は Windows の値のまま (1 = 重大、2 = エラー、3 = 警告、4 = 情報、0 = 指定なし)。`message` は説明の文で、
  引けなければ記録の値か空。種類を見分けるときは文でなく `provider` と `event_id` を使う (文は Windows の言語と版で変わる)
- `truncated: true` は、上限 (500 件・JSON で 700KB) で古い方を落としたか、10 秒で古い方を読み切れなかった。期間を狭めて頼み直す
- 読む送り元と伏せ字の決まりは `docs/host-protocol.md` の「Windows のログ」
- 20 秒答えが無ければ `{ ok: false, error }`。0.5.32 までの拡張は `{ ok: false, error: 'unknown' }`、0.5.32 までの host は
  `{ ok: false, error: '…host を更新してください' }`

読むときの注意:

- **USB の行が無い ≠ USB は止まっていない**。Windows 7 は USB シリアルの切断や無応答を System ログに普通は残さない (実機では未確認)。
  分かるのは主に、PC の側が止まった・眠った・起動し直したことを示す行があったかまで
- **LAN のドライバの行は拾わない** (送り元の名前が機種ごとに違う)。有線の抜けは分からないことが多い

## `usb_ports` (0.5.34〜)

この PC に今つながっている COM ポートと USB の機械を並べる (Refs ippoan/alc-app#1324)。読むだけで、ポートは開かない。引数は無い。
拡張はこのためだけに host を 1 回起動し、答えが来たら切る。Chrome 109 (Windows 7)・担当カメラの無い PC でも使える。

```json
{ "ok": true,
  "ports": [
    { "port": "COM5", "vid": "303A", "pid": "1001", "interface": "00", "name": "USB シリアル デバイス (COM5)", "problem": 0 },
    { "port": null, "vid": "0000", "pid": "0000", "interface": null, "name": "不明なデバイス", "problem": 43 }] }
```

- `port` は `COM5` の形。COM が付いていなければ `null`
- `vid`・`pid` は 4 桁の 16 進の大文字、`interface` は機器の ID の `MI_xx` の 2 桁。無ければ `null`
- `name` は Windows の表示名、無ければ説明の文 (どちらも無ければ空)。MAC アドレスは `***` にする
- `problem` はデバイス マネージャーの問題の番号 (0 = 正常)。状態を取れなければ `null` (正常という意味ではない)
- 入るのは、COM ポート (Ports クラス) の全部、VID `303A` の USB の機器の全部、ほかの USB の機器のうち `problem` が 0 でないもの。
  1 台の機械が何行にもなることがある (まとめない)
- シリアル番号と機器の ID は返さない
- 空の配列は、調べられて 1 台も無かったときだけ。調べられなければ `{ ok: false, error }`
- 10 秒答えが無ければ `{ ok: false, error }`。0.5.33 までの拡張は `{ ok: false, error: 'unknown' }`、0.5.33 までの host は
  `{ ok: false, error: '…host を更新してください' }`

読むときの注意:

- **Windows 7 では、303A:1001 の Interface 0 以外の行が問題 28 (ドライバなし) でも正常な見込み** (実機では未確認)。COM の付く
  Interface 0 の行で判定する
- **一覧に出て問題 0 でも、機械が固まっていないとは言えない**。PC から見えているだけで、機械が答えるかは分からない
- **線や機械の不調で USB の記述子が読めないと、元の VID でなく `0000`:`0000` の「不明なデバイス」で出る**。303A の行が無くても、
  この行があれば USB ごと消えたわけではない

## `print_pdf` (0.5.22〜)

点呼の画面の「印刷」(Refs ippoan/alc-app#1191)。PDF をこの端末に紐づいたプリンターへ IPP (Print-Job) でそのまま送る (ラスタ化はしない)。
拡張はこのためだけに host を 1 回起動し、答えが来たら切る。PDF はどこにも保存しない。

- `printer` は IPv4 のプライベート範囲 (10/8・172.16/12・192.168/16) の `a.b.c.d` か `a.b.c.d:631`。port は 631 だけ (省略時 631)、
  ホスト名は不可 (auth-worker の保存時・拡張・host の 3 か所で同じ規則)。違えば host を起動せずに `{ ok: false, error: 'invalid_printer' }`
- `pdf_base64` は PDF の標準 base64 (空でない文字列・32MB 弱まで。違えば `invalid_pdf`)。host は先頭が `%PDF` でなければ送らない
- `job_name` はプリンターの待ち行列に出る名前 (200 文字まで・省略可。違えば `invalid_job_name`)
- `sides` (0.5.23〜) は片面・両面。端末ごとに管理画面で決めた値。`'one-sided'` (片面) / `'two-sided-long-edge'` (両面・長辺とじ) /
  `'two-sided-short-edge'` (両面・短辺とじ)。省略可 (省略は片面)。それ以外は host を起動せずに `{ ok: false, error: 'invalid_sides' }`。
  0.5.22 の拡張は `sides` を読まずに片面 (プリンターの既定) で送る
- `fit` (0.5.24〜) は用紙に合わせて縮小するか。端末ごとに管理画面で決めた値。`true` / `false`。省略可 (省略は `true`)。
  boolean 以外は host を起動せずに `{ ok: false, error: 'invalid_fit' }`。0.5.23 以前の拡張は `fit` を読まずに縮小なし (プリンターの既定) で送る
- `protocol` (0.5.26〜) は送り方。端末ごとに管理画面で決めた値。`'ipp'` (631 へ IPP。従来どおり) / `'lpr'` (同じ IP の 515 へ LPR (RFC 1179)。
  IPP では受けても刷れない Canon iR-ADV の PDF ダイレクトプリント向け)。省略可 (省略は `'ipp'`)。それ以外は host を起動せずに
  `{ ok: false, error: 'invalid_protocol' }`。`printer` は `'lpr'` でも `a.b.c.d:631` の形のまま (host が同じ IP の 515 へ送る)。
  `'lpr'` では `sides`・`fit` は送れない (プリンターの既定のまま)。0.5.25 以前の拡張は `protocol` を読まずに IPP で送る
- プリンターが受けた (IPP の status が successful-ok 系) ら `{ ok: true }` (0.5.25〜 の host なら `{ ok: true, format }`。`format` は送った形式: プリンターが PDF を挙げていれば `'application/pdf'`、でなければ `'application/octet-stream (自動判別)'`、LPR (0.5.26〜) は `'LPR (application/pdf)'`)。繋がらない・断られた (`IPP status 0x….` / `LPR ack 0x..` 付き) は `{ ok: false, error }`。
  120 秒答えが無ければ `{ ok: false, error }`
- 頼んだ画面のタブが閉じても送り終えるまで待つ (途中で切るとプリンターに半端な PDF が残る)
- 0.5.21 までの拡張は `{ ok: false, error: 'unknown' }`、0.5.21 までの host は `{ ok: false, error: '…host を更新してください' }`
  (1MB を超える PDF は古い host が読まずに終わるので `{ ok: false, error: 'host に繋がりません: …' }`)

## `printer_info` (0.5.27〜)

プリンターの機種名を聞く (Refs ippoan/alc-app#1191。機種ごとにテナント内で共有する印刷の設定を引くため)。拡張はこのためだけに host を
1 回起動し、host が IPP の Get-Printer-Attributes で `printer-make-and-model` と `document-format-supported` を聞いて、答えが来たら切る。

- `printer` は `print_pdf` と同じ規則。違えば host を起動せずに `{ ok: false, error: 'invalid_printer' }`
- 答えは `{ ok: true, model, formats }`。`model` はプリンターの機種名 (例 `'Canon iR-ADV C3530'`)、`formats` はプリンターが挙げた
  document-format の配列。**プリンターに繋がらない・答えが読めないときもエラーにせず** `{ ok: true, model: null, formats: [] }`
  (画面は「機種が分からない」として扱う)。host が文字列でない値を返したら `model` は `null`、`formats` は文字列だけ残す
- 15 秒答えが無ければ `{ ok: false, error }` (host はプリンターの答えを 10 秒まで待つ)。頼んだ画面のタブが閉じたら待たずに切る
- 0.5.26 までの拡張は `{ ok: false, error: 'unknown' }`、0.5.26 までの host は `{ ok: false, error: 'host が古いので使えません。host を更新してください' }`

## `flash_device` (0.5.30〜)

USB の端末のファームを書き直す (復旧)。中身が空の端末・書き込みの途中で切れた端末は、起動に失敗して USB のポートが数秒ごとに消えるので、
ブラウザ (Web Serial) からは書けない。拡張はこのためだけに host を 1 回起動し、host が公開中のファームを取って書く。

- `target` は端末の種類。いまは `'station-c6'` (ESP32-C6 の Station C6) だけ。ほかは host を起動せずに `{ ok: false, error: 'invalid_target' }`。
  **ファームの URL は受けない** (host の表に固定)
- 端末の鍵と血圧計の登録は残る (その領域には書かない)。チップの種類が違えば書かずに `{ ok: false, error }`
- 端末が 2 台以上つながっていれば `{ ok: false, error, devices }`。`devices` は USB のシリアル番号の配列で、`serial` に入れて頼み直す
- 頼む前に、画面が掴んでいるその端末のポートを放すこと (掴んだままだと host が開けない)
- 30 秒〜1 分かかる。240 秒答えが無ければ `{ ok: false, error }`。頼んだ画面のタブが閉じても書き終えるまで待つ
- 書いている間に重ねて頼むと `{ ok: false, error }`
- 拡張のパネルの「Station C6 を復旧」も同じ物を使う (画面からは頼まない)。点呼の画面のタブ (直近 3 分に拡張へ何か送ってきたタブ) を
  拡張の `flashing.html` に替えて (= 画面が閉じてポートを放す) から書き、終わったら (失敗しても) 履歴を 1 つ戻して元の画面に返す。
  新しい権限は使わない。途中経過と結果は `chrome.storage.session` の `recover` (`extension/lib/recover.js`)。
  パネルには、つながっている端末と、つなぎ直しを繰り返しているか (host の `flash_check`) も出す。
  「診断」は同じ退かし方で host の `diag_device` に聞く (版・NFC・血圧計の登録・異常な再起動)。端末は 1 回再起動する。画面からは頼めない
  サイドパネルの無い Chrome (Windows 7) の吹き出しには出さない
- 0.5.28 までの拡張は `{ ok: false, error: 'unknown' }`、0.5.28 までの host は `{ ok: false, error: 'host が古いので使えません。host を更新してください' }`

## `phone-tenko` (つなぎ続ける口、0.5.28〜)

携帯で点呼 (Refs ippoan/alc-app#1237)。点呼の画面がつないでいる間だけ、拡張がこのためだけの host (カメラの host とは別のプロセス) を動かし、
ビーコンを出し続けて、携帯の答えを返す。電波の中身と host の動きは `docs/host-protocol.md` の「携帯で点呼のビーコン」。

```js
const port = chrome.runtime.connect(拡張ID, { name: 'phone-tenko' });
port.postMessage({ type: 'beacon', value: '0011223344556677', until_ms: 1800000000000 });
```

画面 → 拡張:

- `{ type: 'beacon', value, until_ms }`: `value` は 16 進 16 桁、`until_ms` はこの PC の時計の unix ミリ秒 (サーバーとの時計のずれは画面が直す)。
  差し替えも同じ形で送る。`until_ms` を過ぎると host が自分で止める。知らない `type` は捨てる

拡張 → 画面:

- `{ type: 'heard', answers }`: ビーコンが出ている間、1 秒に 1 回。答えが無ければ `answers: []`。1 件は次の形で、16 進はどれも小文字

  | key | 型 | 中身 |
  |---|---|---|
  | `value` | string | 受けたときに出していた値 (16 桁) |
  | `prev_value` | string \| null | 値を替えてから 15 秒の間だけ、その前の値。答えは前の値へのものかもしれないので、画面は 2 通りを試す |
  | `status` | number | 答えの状態 1 バイト (0〜255。bit7 = 画面オン、bit0-6 = 電池 %) |
  | `nonce` | string | 乱数 (8 桁) |
  | `mac` | string | 署名 (24 桁)。拡張も host も検算しない |
  | `count` | number | この 1 秒に受けた数 |
  | `rssi` | number | その強さの中央値 (dBm) |
  | `last_ms` | number | 最後に受けた時刻 (この PC の unix ミリ秒) |

- `{ type: 'state', on, message }`: ビーコンが出ているか。変わったときだけ。`message` は日本語の理由か `null`
  (値の期限切れ・Bluetooth がオフ・広告や受信の中断・スリープから戻った・値の形が違う 等)

切れ方:

- 画面が port を切る・閉じると、host も終わり、電波も止まる
- origin が違う・port の名前が違うときは、何も返さずに切る (host は起動しない)
- host が入っていない・落ちた・古い (0.5.27 まで) ときは、`{ type: 'state', on: false, message }` を送ってから切る。**つなぎ直すのは画面**
  (間隔を空けること)。Bluetooth がオフになった等では切らず、host が 5 秒おきに出し直す
- 画面を 2 つ開くと、host も 2 つ動く
- 0.5.27 までの拡張はこの口を持たない (`onDisconnect` がすぐ来る)

## `phone_tenko_status` (0.5.28〜)

この PC で携帯で点呼が使えるかを 1 回だけ聞く。拡張はこのためだけに host を 1 回起動し、答えが来たら切る。

- `supported: false`: Windows 7 向け (32 ビット) の host、Bluetooth が無い、BLE に対応していない。`message` に理由
- `supported: true` で `message` があれば、いまは使えない理由 (Bluetooth がオフ)。無ければ `null`
- 広告を実際に出せるかは、出してみるまで分からない (出せなければ `phone-tenko` の `state` で返る)
- 0.5.27 までの拡張は `{ ok: false, error: 'unknown' }`、0.5.27 までの host は `{ ok: false, error: 'host が古いので使えません。host を更新してください' }`。
  10 秒答えが無ければ `{ ok: false, error }`
