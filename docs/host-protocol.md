# 拡張 ⇄ alc-cam-host のメッセージ

Chrome の native messaging (4 バイトの長さ + UTF-8 JSON、`host/src/native.rs`)。
host は拡張の background service worker が `connectNative('org.ippoan.alc_cam_host')` して起動する。0.4.6 から、
担当カメラがあって配信中 (cam-room に入れて待機中でない。入れてから 1.5 秒待つ) なら**見る人が居なくても起動したまま**にし、
host は `config` を受けたらすぐカメラの RTSP を張る。拡張が port を切る (stdin が閉じる) のは「停止」・担当カメラの変更・
待機への移行のときと、Chrome の終了・service worker の停止 (Chrome が切る) のときだけ。host は stdin が閉じたらカメラへ TEARDOWN を
書き終えてから終わる (Chrome は port を切ってから約 2 秒で host を終わらせるので、読みの待ちを 250ms にしている)。
起き直した service worker は配信中なら host を起動し直す。stdout にはこの枠以外を書かない (ログは stderr)。

二重起動: 前の host が TEARDOWN を書き終える前に次の host が起動されても、次の host は同じカメラの印 (一時フォルダの
`alc-cam-host-<カメラの host:port の SHA256 の頭>.lock` の排他ロック、`host/src/lock.rs`) が取れるまで RTSP を張らない
(`camera` で「前の host が RTSP を閉じるのを待っています」)。印はプロセスが終われば (落ちても) OS が外す。

1 台のカメラを複数人 (上限 4) が同時に見られる。見る人は cam-room の DO が付ける `viewer_id` で区別する
(cam-room の v2。拡張は `?role=device&proto=2` で入る)。`viewer_id` が無い (古い拡張・v1 の部屋) ときは
`""` を 1 人ぶんの id として同じ道を通る。

## 拡張 → host

| type | 中身 | いつ |
|---|---|---|
| `config` | `rtsp_url`, `stun` (`host:port`), `name` (録画の画面のカメラ名、0.5.15〜。SD の並びの手がかり) | 起動直後に 1 回。host はこれを受けたら見る人を待たずに RTSP を張る |
| `start` | `viewer_id` | cam-room で `peer_joined {role: admin, viewer_id}` を受けた時 (見る人が来た)。同じ id なら作り直し |
| `stop` | `viewer_id` | `peer_left {role: admin, viewer_id}` の時。cam-room の WebSocket が切れた時は居た全員ぶん。その人の PeerConnection だけ畳む (最後の 1 人でも RTSP は張ったまま) |
| `sdp_answer` | `viewer_id`, `sdp` | cam-room から answer が来た時 |
| `ice_candidate` | `viewer_id`, `candidate` (RTCIceCandidateInit) | 見る側が trickle で送ってきた時 (任意。読めなければ捨てる) |
| `pointer` | `viewer_id`, `pointer` (`{t, x, y}`) | 拠点 PC の画面共有を見ている管理者のマウス (0.5.2〜)。拡張の `cam_pointer` から。この PC の本物のカーソルを動かし、click で左クリックする (0.5.3〜。下の「画面共有のマウス」)。カメラの host が無ければ拡張がこれだけのために起動する (`config` は送らない) |
| `idis_list` / `idis_list_day` / `idis_fetch` / `idis_cancel` | `id` ほか | IDIS の NVR の録画 (0.5.8〜)。下の「IDIS の NVR の録画」。拡張はこれだけのために host を起動する (`config` は送らない) |
| `legacy_alc_read` / `legacy_alc_pick` | `id`, `dir` | 旧アルコール検知機の記録を読む (0.5.18〜)・そのフォルダを選ぶ窓を出す (0.5.20〜)。下の「旧アルコール検知機の記録」。拡張はこれだけのために host を起動する (`config` は送らない) |
| `print_pdf` | `id`, `printer`, `pdf_base64`, `job_name`, `sides` (0.5.23〜), `fit` (0.5.24〜), `protocol` (0.5.26〜) | PDF をプリンターへ IPP (0.5.26〜 は LPR も) で送る (0.5.22〜)。下の「印刷」。拡張はこれだけのために host を起動する (`config` は送らない) |
| `printer_info` | `id`, `printer` | プリンターの機種名と扱える形式を IPP で聞く (0.5.27〜)。下の「印刷」。拡張はこれだけのために host を起動する (`config` は送らない) |
| `flash_device` | `id`, `target`, `serial` | USB の端末のファームを書き直す (0.5.30〜。`flash.rs`)。`target` は `station-c6` だけ。拡張はこれだけのために host を起動する (`config` は要らない) |
| `flash_check` | `id` | つながっている USB の端末を 4〜9 秒見る (0.5.30〜)。ポートは開かない。答えは `flash_devices` |
| `diag_device` | `id`, `target`, `serial` | USB の端末を 1 回再起動させて状態を聞く (0.5.30〜。`diag.rs`)。引数は `flash_device` と同じ。答えは `diag_done` か `flash_error` |
| `beacon` / `phone_tenko_status` | `value`, `until_ms` / `id` | 携帯で点呼のビーコンを出す (差し替えも同じ)・この PC で使えるか (0.5.28〜)。下の「携帯で点呼のビーコン」。拡張はこれだけのために host を起動する (`config` は送らない) |
| `windows_log_read` | `id`, `from_ms`, `to_ms` | この PC の Windows の System ログの、USB・電源などの行を読む (0.5.33〜)。下の「Windows のログ」。拡張はこれだけのために host を起動する (`config` は送らない) |
| `usb_ports` | `id` | この PC につながっている COM ポートと USB の機械を並べる (0.5.34〜)。下の「つながっている機械」。拡張はこれだけのために host を起動する (`config` は送らない) |
| `update_check` | `chrome` (Chrome の版の頭の数、0.5.21〜。分からなければ無し) | 6 時間ごととパネルの「今すぐ確認」。配信中は動いている host へ。host が動いていなければ (停止・待機・担当カメラ待ち) 拡張はこれだけのために起動し (`config` は送らない = RTSP は張らない)、`update` の答えが来たら切る |

知らない `viewer_id` の `sdp_answer` / `ice_candidate` は無視して `log` を返す。上限を超える `start` は断って `peer` (`closed: true`) を返す (0.4.6 までは `log`)。

## host → 拡張

| type | 中身 | 意味 |
|---|---|---|
| `ready` | `version` | 起動した。拡張は居る見る人ごとに `start` を送り直す (host が落ちて起動し直した時のため) |
| `sdp_offer` | `viewer_id`, `sdp` | 拡張は cam-room へ `sdp_offer {viewer_id, sdp}` として送る (`viewer_id` が `""` なら付けない)。**候補は全部入っている (non-trickle)** |
| `camera` | `ok`, `message` | カメラ (RTSP は 1 本) の状態 (受信中 / 再接続待ち / 前の host の終わり待ち)。文言に資格情報・宛先は入れない |
| `peer` | `viewer_id`, `ok`, `message`, `closed` | その見る人との接続の状態 (STUN で確認中 (0.4.8〜) / answer 待ち / 接続 (P2P) / 失敗 / 離れた)。`closed: true` (0.4.7〜) は host がその人の PeerConnection を畳んだ (切れた・見る側が閉じた・繋がらなかった・answer が来なかった・上限で断った・`stop`)。拡張は見る人の一覧から外す (cam-room の `peer_left` が来ないまま切れた人を「見る人」に数え続けないため。同じ人が入り直せば `peer_joined` でまた足す)。古い拡張は `closed` を見ない |
| `log` | `message` | 診断用 |
| `idis_days` / `idis_hours` / `idis_progress` / `idis_done` / `idis_error` | `id` ほか | IDIS の NVR の録画の答え (0.5.8〜)。下の「IDIS の NVR の録画」 |
| `legacy_alc_files` / `legacy_alc_picked` / `legacy_alc_error` | `id` ほか | 旧アルコール検知機の記録の答え (0.5.18〜)。下の「旧アルコール検知機の記録」 |
| `print_done` / `print_error` | `id` (`print_done` は `format` (0.5.25〜)、`print_error` は `message` も) | `print_pdf` の答え (0.5.22〜)。下の「印刷」。`print_error` は `printer_info` の宛先が違うときにも返す (0.5.27〜) |
| `printer_info` | `id`, `model` (文字列か null), `formats` (文字列の配列) | `printer_info` の答え (0.5.27〜)。下の「印刷」 |
| `flash_done` / `flash_error` | `id` (`flash_done` は書いた端末の `serial`、`flash_error` は `message` と `devices`) | `flash_device` の答え (0.5.30〜)。`devices` は端末が 2 台以上あって選べなかったときの USB のシリアル番号 |
| `flash_progress` | `id`, `stage`, `percent` | `flash_device` の途中経過 (0.5.30〜)。`stage` は `download` / `search` / `write` |
| `flash_devices` | `id`, `devices` | `flash_check` の答え (0.5.30〜)。`devices` は `{serial, blinking}` の配列。`blinking` は見ている間に 2 回以上つなぎ直した (中身が空か、壊れて起動できない見込み) |
| `diag_done` | `id`, `serial`, `report` | `diag_device` の答え (0.5.30〜)。`report` は `version` (動いている版)・`published` (公開中の版)・`flavor`・`nfc` (使えるか)・`bp_bonded` (血圧計の登録)・`bp_enabled`・`crash` (記録に残る直近の異常な再起動の理由)・`boot_log` (起動の記録が残っているか。false なら `crash` が null でも無かったとは言えない)。分からない物は null |
| `heard` / `state` / `phone_tenko_status` | `answers` / `on`, `message` / `id`, `supported`, `message` | 携帯で点呼 (0.5.28〜)。下の「携帯で点呼のビーコン」 |
| `windows_log` / `windows_log_error` | `id` ほか | `windows_log_read` の答え (0.5.33〜)。下の「Windows のログ」 |
| `usb_ports` / `usb_ports_error` | `id` ほか | `usb_ports` の答え (0.5.34〜)。下の「つながっている機械」 |
| `restart` | `message` | (0.4.6〜) 自己更新で exe を入れ替えたので、見る人が居ない今のうちに TEARDOWN して終わる。拡張は待たずに起動し直す (古い拡張は知らない type を捨て、落ちたものとして 1 秒後に起動し直す) |
| `update` | `state`, `current`, `latest`, `message`, `extension_deferred`, `extension_on_idle`, `extension_installed` | 自己更新 (`host/src/update.rs`、host の exe と拡張のフォルダ)。`state` は `checking` → `latest` (最新) / `installed` (`latest` の版を入れた。host は見る人が居ないときに `restart` して新しい exe で起動し直す、拡張はディスクの manifest.json の版が変わるので拡張が読み込み直す) / `deferred` (見る人が居るので拡張は後で) / `failed` (今の版のまま) / `unsupported` (Windows 以外)。`message` は人が読む説明。`extension_deferred` (0.4.5〜): 新しい拡張を見る人が居る間は待たせた。`extension_on_idle` (0.4.9〜): その拡張は host が見る人 0 人になった巡で自分から入れるので、拡張は 2 分後の確認し直しを予約しない (`false` か無い = 0.4.8 までの host。拡張は 2 分後に確認し直す)。`extension_installed` (0.4.9〜): この確認で拡張のフォルダを入れ替えたか、版はそのままで manifest をこの PC の Chrome に合わせて書き換えた (0.5.21〜。114 未満なら `sidePanel` の権限と `side_panel` を除き、114 以降なら戻す。違うときだけ)。拡張は見る人が居ても読み込み直す (host が見る人 0 人を確かめたか、見る側の強制) |

## host の中の流れ

見る人ごと (`start` 1 回ぶん、`host/src/peer.rs`):

1. カメラへ向かう経路で LAN の IP を決め、その IP の UDP を 1 本開く (見る人ごとに別の UDP)
2. STUN で外から見えるアドレスを 1 回聞く (取れなければ LAN 内だけで繋がる)。0.4.8 から、聞くのは 1. の UDP の写しを持った
   別スレッドで、`start` の処理は答えを待たずに戻り `peer` (STUN で外のアドレスを確認中) を返す。答え (最大 1.5 秒) を待つ間も
   既に見ている人の映像・ICE は止まらない (0.4.7 までは main の巡が止まり、見ている人が途切れとみなしてつなぎ直していた。
   Refs ippoan/alc-app#831)。srflx 候補は NAT がローカルの port ごとに付けた対応なので、別の UDP で聞いた答えは使わない
3. 答えが来たら (取れなかったときも) host 候補 + srflx 候補を入れた offer (映像 H.264 sendonly + 音声 PCMU sendrecv + データチャネル `ptz`) を作って返す。
   音声は映像と同じ stream id (`alc-cam`) なので、`event.streams[0]` を video に付けるだけの見る側でも映像は変わらない
4. answer を受け、ICE が繋がったら H.264 をそのまま (再エンコードなし) 送る。カメラの音は PCMU 20ms ごと (下の「音声」)。
   0.4.10 から、溜めた GOP はデータチャネル `ptz` が開いてから流し始める (開かない古い見る側には繋がって 2 秒後)。
   チャネルが開いたら `peer` (`接続 (P2P)・チャネルまで N ms`) と `log` を返す
5. `stop` / 切断 (ICE の Disconnected、見る側が PeerConnection を閉じた = DTLS の close_notify・SCTP が切れた) / offer から 30 秒 answer が来ない /
   answer から 30 秒繋がらない → その人の分だけ畳み、拡張へ `peer` (`closed: true`) を返す。他の人には響かない。
   0.4.10 から `message` に理由 (str0m のイベント・繋がってからの秒数・最後の受信と最後の STUN からの経過・受信の数) を入れ、同じ行を `log` にも出す
6. UDP の受信は 1 巡で 1 人ぶん溜まっている分を最大 32 個まとめて処理する (0.4.9 までは 1 巡 1 個で、見る人が多いと STUN・SCTP の返事が遅れた)

診断の `log` (0.4.10〜。見る人ごと):

| 行 | いつ |
|---|---|
| `見る人 <id>: 接続 (P2P)・チャネルまで <N> ms` | データチャネル `ptz` が開いた (ICE/DTLS が繋がってからの時間) |
| `見る人 <id>: GOP を流し始め (<チャネルが開いた / チャネルが開かないまま 2 秒>・接続から <N> ms): <F> フレーム <B> バイト` | 溜めた GOP を流し始めた |
| `見る人 <id>: ICE <状態> (…)` | 繋がった後に ICE の状態が変わった (選んだ組が落ちて探し直す等) |
| `見る人 <id>: 入り直し (前の PeerConnection を畳んで作り直す)` | 居る見る人と同じ `viewer_id` の `start` が来た (拡張の `ready` 後の送り直し等。見る側の前の PeerConnection は約 30 秒後に failed になる) |
| `見る人 <id>: 畳みました: <理由> (接続から <S> 秒・最後の受信 <T> 秒前・最後の STUN <T> 秒前・受信 <N> 個)` | 切れた・繋がらなかったので畳んだ |

カメラ (`host/src/camera.rs`・`host/src/hub.rs`):

- RTSP はカメラにつき 1 本 (`crates/cam-rtsp`、Digest 認証、TCP interleaved)。`config` を受けたら開き、見る人が 0 人でも張ったまま。
  カメラへ TEARDOWN を送るのは host が終わるとき (stdin が閉じた・`restart`) だけ
- 切れたら (カメラの再起動・LAN の瞬断・10 秒何も来ない) 1 秒 → 2 → 4 … → 60 秒の指数バックオフで張り直す (1 分以上流れていれば 1 秒に戻す)。
  見ている人の PeerConnection は畳まず、張り直した後の最初の IDR から流し直す。RTP の時刻はカメラが 0 から数え直しても
  前の続きに付け替える (`hub` の `Timeline`。戻ると受け手が古いフレームとして捨てる)
- 届いたフレームは、繋がっている見る人全員の PeerConnection へ複製して書く
- 直近の GOP (キーフレームから) を 1 つ持つ。後から繋がった見る人にはまずそれを流し、以後は他の人と同じフレームを流す。
  0.4.10 から、流し始めるのはその人のデータチャネル `ptz` が開いてから (開かない見る側は繋がって 2 秒後)。繋がった直後に
  GOP (最大 300 フレーム) を一気に流すと同じ UDP で始まる SCTP の INIT 系と重なって落ち、チャネルが開くまで SCTP の再送
  (初期 RTO 3 秒の倍々) を待つことがあったため (Refs ippoan/alc-app#838)。流すのも一気にでなく、見る人ごとに 1 MB/s
  (一度に 64 KB まで) を超えないよう巡ごとに分ける。流している間に来たフレームは後ろに並べ、追いついたら以後はそのまま渡す
  キーフレームの AU は先頭に SPS/PPS を必ず含むので、途中参加でもデコーダが組める。
  見る人が居ない間も GOP は更新し続けるので、最初の 1 人も繋がった瞬間に映る。RTSP が切れたら GOP は捨てる。
  GOP が無ければ (キーフレームがまだ来ていなければ) 次の IDR から流す

カメラ中継規約 (ippoan/alc-gw の `docs/camera-relay-convention.md`) との対応:
映像は H.264 パススルー (規約の「映像のみ」に対し、0.4.4 から音声を足した)・STUN のみ (TURN なし)・device 側 non-trickle・見る人の出入りで
PeerConnection を起こす/畳む、は同じ。違いは device (拡張の service worker) が Chrome の動いている間だけ居ること、
cam-room v2 で見る人を複数持てること、0.4.6 から RTSP を見る人の出入りではなく配信中かどうかで張る/閉じること
(見る人が居ない間もカメラ → 拠点 PC の LAN に stream2 が 1 本流れる。上りの WAN は見る人が居なければ使わない)。上り帯域は 人数 × stream2 になる。

## 見る側 ⇄ host: 首振り (データチャネル `ptz`)

host の offer には映像のほかにデータチャネル `ptz` (ordered・reliable) が 1 本入っている。繋がると見る側の
`RTCPeerConnection` に `datachannel` イベントで届く。映像と同じ P2P の経路で、**拡張・cam-room は関わらない**
(cam-room に入れる人 = admin と運行管理者席は全員操作できる)。中身は 1 通 1 個の JSON 文字列。
首振りより前の host は `ptz` を出さないので、見る側は届かなければボタンを出さない。

host → 見る側:

| event | 中身 | いつ |
|---|---|---|
| `caps` | `dirs` (`["up","down","left","right"]`), `home` (bool), `presets` (`[1,2,3,4]`), `zoom` (bool) | チャネルが開いた直後に 1 回と、`hello` を受けたとき (下の「caps の送り直し」)。見る側はこれを見てボタンを出す |
| `result` | `action`, `ok`, `unsupported`, `message` | 命令の結果。命令した人にだけ返す |

```json
{"type":"ptz","event":"caps","dirs":["up","down","left","right"],"home":true,"presets":[1,2,3,4],"zoom":false}
{"type":"ptz","event":"result","action":"move","ok":true,"unsupported":false,"message":""}
```

見る側 → host (`type` は `ptz`):

| action | 中身 | 意味 |
|---|---|---|
| `move` | `dir` (`up` / `down` / `left` / `right`) | その向きへ動かす。**押している間 300ms ごとに再送する** (1 秒再送が無ければ host が止める) |
| `stop` | — | 離した。自分の `move` だけ止める (後から他の人が動かしていればそちらは止めない) |
| `home` | — | ホームポジションへ |
| `preset` | `preset` (1〜4) | プリセット位置へ (位置の登録はカメラの管理画面で) |
| `zoom` | `dir` (`in` / `out`) | このカメラは非対応。`unsupported: true` を返す |

`result` の返し方: `move` は押し始め (向きを変えた時も) の 1 回目のステップの成功と、すべての失敗を返す。
`stop` はすぐ `ok`。`home` / `preset` はカメラの応答で返す。読めない命令は `ok: false` と理由を返す。
`unsupported: true` はカメラがその CGI を持たない (404) か、ズーム。`message` に資格情報・宛先は入れない。

host の中 (`host/src/ptz.rs`、交通整理は `crates/cam-ptz`):

- カメラの管理画面 (RTSP URL と同じホストの 80 番、同じアカウント、HTTP Digest) の公開仕様の CGI を叩く:
  方向は `POST /camera-cgi/com/ptz.cgi?move=<dir>&stepSize=1` (1 回で 1 ステップ動く形なので、押している間は
  host がステップを繰り返す)、ホームは `move=home`、プリセットは `POST /camera-cgi/com/ptzconfig.cgi?movepresetpoint=<n>`
- カメラへの要求は常に 1 本ずつ (前の応答を待つ。仕様の「API は同時 3 セッションまで」と RTSP の分を食わないため)。
  ステップの間は最短 200ms。見る人 4 人の命令は最後に来たもの優先 (押し続けの再送は間引かれ、まだ送っていない
  プリセットは後の命令で上書きされる)。失敗したら押し続けでも繰り返さない。見る人が離れたらその人の命令は捨てる
- e2e の偽カメラだけ、管理画面の port を環境変数 `ALC_CAM_HTTP_PORT` で変える

### caps の送り直し (`type: "hello"`、0.4.7〜)

見る側のつなぎ直しが続くと、新しいチャネルが遅れて開く・`caps` を取りこぼすことがある (方向キー・版の行・「押して話す」が出ない)。
見る側は同じデータチャネル `ptz` に `hello` を送れば、host はチャネルが開いたときと同じ `caps` 3 通 (首振り → 通話 → 自己更新) を
**その人にだけ**送り直す。何度送ってもよい (送るたびに 3 通返る)。`type` 以外の欄は見ない。

| 向き | メッセージ | いつ |
|---|---|---|
| 見る側 → host | `{"type":"hello"}` | チャネルが開いたあと、`caps` が揃っていないとき (送る時機は見る側が決める) |
| host → 見る側 | `ptz` の `caps`・`talk` の `caps`・`update` の `caps` の 3 通 (形は各節のとおり) | `hello` を受けたとき |

```json
{"type":"hello"}
```

0.4.6 までの host は `hello` を知らず、黙って捨てる (首振り・通話・自己更新のどの `type` にも当たらないので何も返さない。
エラーも返さない)。見る側は版を問わず送ってよい。`update` の `caps` の版は送り直す時点のもの (自己更新で拡張の版が変わっていれば新しい版)。

## 音声 (カメラのマイクとスピーカー、0.4.4〜)

聞く (カメラのマイク → 見る人全員) と話す (見る人 1 人の声 → カメラのスピーカー) を、映像と同じ PeerConnection の
音声 1 本 (PCMU・8kHz・sendrecv) で運ぶ。拡張・cam-room は関わらない。0.4.3 までの host の offer には音声が無いので、
見る側は音声のトラックが無ければ音のボタンを、`talk` の `caps` が来なければ「押して話す」を出さない。

形式 (I-O DATA の公開仕様 iodata-solution/qwatch-api の `QwatchAPI_Specification.html`。対象は TS-NS310W 等で、
TS-NS320W も同じとみなしている):

| 向き | カメラ側 | WebRTC 側 | 変換 (`crates/cam-audio`、pure Rust) |
|---|---|---|---|
| 聞く | RTSP の音声トラック。仕様は「音声 AAC (32kHz)」。SDP の `m=audio` の `a=rtpmap:<pt> MPEG4-GENERIC/<rate>` と `a=fmtp: … config=<AudioSpecificConfig>` で見分ける | PCMU 8kHz | AAC (RFC 3640 AAC-hbr の AU) をデコード → モノラル → 8kHz → μ-law。G.711 (PCMU / PCMA) のカメラはそのまま 8kHz の μ-law に |
| 話す | `GET /camera-cgi/audio/transmit.cgi` (Keep-Alive、HTTP Digest、管理画面の port = 80)。受ける形式は応答の `Content-Type` で `audio/aac-lc` (ADTS・8kHz) / `audio/aac` (ADTS・16kHz) / `audio/gsm` | PCMU 8kHz | μ-law → 8kHz / 16kHz → AAC-LC (ADTS、16 / 24kbps、TNS なし)。GSM は非対応 (仕様では TS-NS310W は AAC のみ) |

- RTSP: 映像の SETUP のあとに音声のトラックも同じセッションで SETUP する (interleaved 2-3)。カメラが断ったら (2xx 以外・
  映像と同じ番号を返した) 音声なしで PLAY する。AAC のデコーダは filmcraft-aac、LATM (`MP4A-LATM`) と HE-AAC は使わない
- 聞く: 音は映像を流し始めた人 (GOP を渡した人) 全員へ同じものを書く。送れない人がいても外さない (映像は続ける)
- 話す: `transmit.cgi` は 401 なら Digest を付けて**繋ぎ直して**送り直す (仕様: 一部の版は切断・再接続しないと受けない)。
  `200 OK` の後ろ (ヘッダか本文) に `Content-Type: audio/…` が来たら送り始める。1.5 秒待っても来なければ `audio/aac` とみなす。
  `Too many users` は他の誰か (カメラのアプリ等) が通話中。1 回に書くのは 330 バイトまで (仕様の受信の上限)。
  誰かが話している間だけ接続を 1 本保ち、話す人が替わっても繋ぎ直さない。誰も話さなくなったら切る (= カメラ側の通話も終わる)

### 見る側 ⇄ host: 通話の順番 (データチャネル `ptz` の `type: "talk"`)

首振りと同じデータチャネル `ptz` に `type` が `talk` のメッセージを載せる (首振りの見る側は `type` が `ptz` でないものを捨てる)。

見る側 → host:

| action | 意味 |
|---|---|
| `start` | 押した。**押している間 500ms ごとに送り直す** (1.5 秒送り直しが無ければ host は離したとみなす) |
| `stop` | 離した。今話しているのが自分のときだけ効く |

```json
{"type":"talk","action":"start"}
```

声は、押している間だけ音声の送り口 (`RTCRtpSender`) にマイクのトラックを付けて送る (離したら `replaceTrack(null)`)。
answer で音声を `sendrecv` にしておけば付け外しに再ネゴシエーションは要らない。host は話している人以外の声を捨てる。

順番 (`cam_audio::Floor`): 同時に話せるのは 1 人。**後から押した人が優先**。外された人は押したまま (送り直し) では取り返さず、
離して押し直すと取り返す。カメラ側で話せなかった人 (`result` の `ok: false`) も押し直すまで受けない。

host → 見る側:

| event | 中身 | いつ |
|---|---|---|
| `caps` | `speak: true` | チャネルが開いた直後に 1 回と `hello` を受けたとき (首振りの `caps` の直後)。見る側はこれを見て「押して話す」を出す |
| `state` | `talking` (誰かが話している), `mine` (受け取った人自身が話している) | 話す人が替わるたびに全員へ |
| `result` | `ok`, `busy` (他の誰かがカメラで通話中), `message` | 話している人へ、カメラのスピーカーに繋がった (`ok: true`、`message` に形式) か、繋がらなかった・切れたか |

```json
{"type":"talk","event":"caps","speak":true}
{"type":"talk","event":"state","talking":true,"mine":false}
{"type":"talk","event":"result","ok":false,"busy":true,"message":"他の人がカメラで通話中です"}
```

e2e の偽カメラ (`test/fake-rtsp.mjs` / `test/fake-cgi.mjs`) は AAC 32kHz の音声トラック (`test/fixture.aacbin`、
`cargo run -p cam-audio --example aac-fixture -- test/fixture.aacbin` で作り直せる) と `transmit.cgi` (Digest・`audio/aac`・
2 本目は `Too many users`) を持つ。見る側 (`test/viewer.html`) は Chrome の偽マイクで話す。

## 見る側からの自己更新の確認 (データチャネル `ptz` の `type: "update"`、0.4.5〜)

管理者の画面 (カメラ一覧・遠隔点呼のカメラ欄) から、拠点 PC の自己更新を頼める。中身は拡張の「今すぐ確認」(`update_check`) と同じ
`update::check` で、経過・結果は拡張 (`update`) と見る人全員へ返す。0.4.4 までの host は `caps` を出さないので、見る側はボタンを出さない。

| 向き | メッセージ | いつ |
|---|---|---|
| host → 見る側 | `{"type":"update","event":"caps","host":"0.4.5","extension":"0.4.5"}` (`extension` は host の隣の `extension\manifest.json` の版。読めなければ null) | チャネルが開いた直後と `hello` を受けたとき (首振り・通話の `caps` の後) |
| 見る側 → host | `{"type":"update","action":"check"}` | 「更新を確認」を押した。確認中に重ねて来たものは捨てる (force も) |
| 見る側 → host | `{"type":"update","action":"check","force":true}` (0.4.9〜) | 「強制で切り替える」を押した (`deferred` のときに出す)。見る人が居ても拡張を入れ替え、host の exe も見る人を待たずに `restart` する。**見ている人の映像は一度切れる** (拡張の読み込み直し・host の起動し直し)。`force` を知らない 0.4.8 までの host は普通の check として扱う |
| host → 見る側 | `{"type":"update","event":"state","state","current","latest","message"}` (`state` は拡張への `update` と同じ: checking / latest / installed / deferred / failed / unsupported) | 確認の経過・結果。見る人全員へ |

- host の exe は入れ替えた後、見る人が全員抜けたところで `restart` を拡張へ送って終わり、拡張が起動し直して新しい版で動く
  (0.4.5 までは見る人が抜けると host が終わったので次の起動で自然に替わったが、0.4.6 から配信中は終わらないため)
- 拡張は見る人が居る間は入れ替えない (`Part::Deferred`、`state` は `deferred`)。そのとき host → 拡張の `update` に `extension_deferred: true` を付ける。
  0.4.9 から host はその待ちを覚えておき (`update::Plan`)、**見る人が 0 人になった巡で確認し直して入れる** (拡張の 2 分後の確認し直しは
  `extension_on_idle: true` を見て予約しない。二重に走らせない)。入れたら `extension_installed: true` を返し、拡張が読み込み直す。
  exe も入れ替えていたら、拡張の確認し直しが済んでから `restart` する。起動したときディスクの拡張が自分より古い
  (exe だけ入れ替えて起動し直した) ときも同じ待ちにする。
  0.4.8 までは拡張の 2 分後の確認し直しだけで、その時点で見る人が居ればまた後回しになった (切って 2 分以内に繋ぎ直す・
  見る人が絶えない拠点では入れ替わらない。2026-12-07 北九州で host v0.4.8・拡張 v0.4.7 のまま残った。Refs ippoan/alc-app#837)
- 強制 (`force: true`) は見る人を数えずに確認する。拡張を入れたら拡張が読み込み直し (見ている人は一度切れて繋ぎ直す)、
  exe を入れたら見る人が居ても `restart` する
- 入れ替え済みの exe と同じもの (SHA256 が同じ) は落とし直さない (待ちの間の確認し直しで 5MB を繰り返し落とさない)

## 画面共有のマウス: 管理者がこの PC のカーソルを動かし、クリックする (stdin の `pointer`、0.5.2〜。本物のカーソルは 0.5.3〜)

管理者が拠点 PC の画面共有 (alc-app の画面共有。映像は host と関係の無い別の PeerConnection) を見ながら、映像の上でマウスを
動かす・押すと、**この PC の本物のカーソルが動き、左クリックされる**。押した所には送り手の色の波紋が 1 回出る。
カメラには繋がない。道筋:

```
管理者の画面共有ビュー → 画面共有のデータチャネル → この PC の画面共有のアプリ → (見えない iframe・BroadcastChannel。鍵と同じ道)
→ 同じ PC の alc の画面 → 拡張 cam_pointer (docs/extension-messages.md) → host の stdin の pointer → カーソル
```

`pointer` (1 通 1 個の JSON。キーは `t`):

| t | 中身 | すること |
|---|---|---|
| `move` | `x`, `y` (0..1) | 共有している画面 (プライマリモニター) に対する割合の位置へカーソルを動かす (`SendInput` の絶対座標の移動 + `SetCursorPos`。タッチパネルの PC で、タッチの後に隠れたカーソルも表に出る)。見る側は最大 30Hz に間引く |
| `click` | `x`, `y` (0..1) | その位置へ動かして左クリック (`SendInput`、down → up)。押した所に波紋 |
| `hide` | — | 何もしない (管理者のマウスが映像から外れた) |

```json
{"type":"pointer","viewer_id":"screen-share","pointer":{"t":"move","x":0.5,"y":0.25}}
```

- 範囲外の `x`・`y` は端に寄せる。数でない・欠けている・**知らない `t`** は黙って捨てる (後方互換)
- host も 30Hz に間引く (最後の位置優先、`cam_pointer::Board`)。3 秒 move (か click) が来なければ区切る (カーソルはそのまま)
- この PC の人のマウス・クリックはいつもどおり効く。カーソルは 1 つなので、管理者が動かした瞬間はそちらへ飛ぶ。
  波紋の窓はクリックを素通しにし、入力を奪わない (`WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`)
- 管理者権限で動いている窓 (UAC の確認・管理者で開いたアプリ) は Windows の決まり (UIPI) で押せない
- 起動時に `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)` (座標は物理ピクセル)。変換先は**プライマリモニター**
  (`MonitorFromPoint` + `GetMonitorInfoW`。画面共有で「画面全体」に選ぶ画面と同じ前提)
- 波紋は画面のキャプチャに映る (`WDA_EXCLUDEFROMCAPTURE` は使わない)。管理者にも押した所が見える
- 1 台の PC でカメラごとに host が動くので、**動かすのは 1 つの host だけ**。動かしている間だけ一時フォルダの
  `alc-cam-host-pointer.lock` の排他ロック (カメラの印と同じ `File::try_lock`、`host/src/lock.rs`) を持ち、3 秒来なければ外す。
  取れない host は動かさない (`log` に 1 回だけ)。印のファイル自体が扱えなければ印なしで動かす
- 動かすのは **Windows だけ** (`host/src/pointer/win.rs`)。他の OS は `log` だけ (e2e はこれを見る)
- 0.5.1・0.5.2 にあったカメラの PeerConnection のデータチャネル `pointer` (色の丸を出すだけ) は、使う見る側が無いので 0.5.3 で外した

拡張へ返す `log` (拡張の console に `[host <カメラ名>]`、ポインタのためだけの host は `[host pointer]` で出る):

| message | いつ |
|---|---|
| `<viewer_id>: カーソルを動かします (x=<割合> y=<割合>)` | 区切りの後の最初の move |
| `<viewer_id>: 左クリック (x=… y=…)` | click |
| `カーソルは同じ PC の他の host が動かしているので、この host は動かしません` | 印が取れなかった (取れるまで繰り返さない) |
| `カーソルを動かすのは Windows だけです (この OS ではログだけ)` | Windows 以外で最初に動かそうとした |

## IDIS の NVR の録画 (0.5.8〜。`host/src/idis.rs`、プロトコルは `crates/cam-idis`)

拠点の IDIS の NVR (DirectIP、TCP 8016、平文) から、録画のある日・時間の一覧を読み、指定したカメラと時間帯を MP4 にして
**host の PC に保存する**。映像は native messaging では送らない (1 通 1MB の上限)。拡張はパネルの「IDIS 録画の取り出し」から、
カメラの host とは別に、このためだけに host を起動する (`extension/lib/idis.js`。用が済んで 60 秒で切る)。
Windows 7 向けの 32 ビット host (`i686-win7-windows-msvc`) には入れない (`host/src/idis_off.rs` が `idis_error` で断る。
パネルもサイドパネルの無い Chrome では欄を出さない)。

**接続先・ユーザー名・パスワード** (0.5.10〜): 拡張が、担当カメラのうち NVR のチャンネル (RTSP の path が `trackID=N`。
録画の画面で NVR の IP と `trackID=N` で登録したカメラ) の RTSP の host・ユーザー名・パスワードを要求の `nvr` `{host, user, password}` に、
そのチャンネルの名前を `names` (CH1〜CH8 の順) に付ける (`extension/lib/idis.js` の `nvrFromCameras`。DirectIP は RTSP と同じアカウント、
port は 8016)。host はそれで繋ぐ (パスワードは SHA-256 にしてから送る。ログに出さない)。担当に NVR のチャンネルが無い PC では付けず、
host は次の設定ファイルを使う: exe の隣の `idis.json`
(`%LOCALAPPDATA%\alc-cam\idis.json`)。パスワードは SHA-256 (大文字 16 進 64 桁) で持つ。作り方は
`alc-cam-host.exe idis-setup <NVR の IP[:8016]> [ユーザー名]` (パスワードは環境変数 `IDIS_PASSWORD` から読む。書いたあとログインを試す)。
環境変数 `IDIS_NVR` / `IDIS_USER` / `IDIS_PASSWORD` があればファイルより優先する (実機の試験用)。任意で `out_dir` (保存先。既定は
`%USERPROFILE%\Videos\IDIS`) と `cameras` (カメラ 0, 1, … の表示名) を書ける。

**注意: ログインはパスワードの SHA-256 を平文で送る。8016 番を社内 LAN の外に出さない。**

| 拡張 → host | 中身 | 答え |
|---|---|---|
| `idis_list` | `id`, (`nvr`, `names`) | `idis_days` `{id, cameras, days: [{date: "YYYY-MM-DD", cams: [0, 2]}]}` (古い順) |
| `idis_list_day` | `id`, `date` (`YYYY-MM-DD`), (`nvr`, `names`) | `idis_hours` `{id, date, cameras, hours}`。`hours[h]` は h 時に録画のあるカメラ (その日に無ければ `[]`) |
| `idis_fetch` | `id`, `cam` (0 始まり = CH1), `from`, `to`, (`nvr`, `names`) (`YYYY-MM-DD HH:MM[:SS]`、`T` 区切りも可。NVR の時計) | 約 1 秒分ごとに `idis_progress` `{id, time, frames, bytes}`、終わりに `idis_done` `{id, path, name, width, height, first, last, frames, gaps, bytes}` |
| `idis_cancel` | `id` | 取り出し中の `id` を止める (`idis_error` の「取り消しました」。書きかけは消す) |

失敗はどれも `idis_error` `{id, message}` (設定が無い・繋がらない・ログインできない・録画が無い等)。`cameras` はカメラ 0〜7 の表示名
(`CH1 構内１` / `CH2`)。要求は host の中で 1 件ずつ (NVR への接続は同時に 1 本、1 件ごとに繋いでログインする)。

取り出しの中身 (`cam_idis::fetch`): 時単位の一覧で `from` 以降の録画のある最初の時刻へ寄せ、Goto と再生 (0xb3) を送ってから、
フレーム要求 (0xab) を繰り返す (1 回で約 1 秒分の 0xac、最後に 0xad)。最初のキーフレームより前は捨てる。フレームが返らない
(= 録画の途切れ) ときは 10 秒・20 秒…640 秒ずつ進め、時単位の一覧で録画の無い時間帯を飛ばす。MP4 は再エンコードせず
(SPS/PPS は avcC へ)、時刻は NVR のミリ秒カウンタの差 (1 秒を超える差は直前の長さ)。書きかけは `.mp4.part` に置き、
終わったら `.mp4` に rename する (ファイル名は `CH1_20261210-120000_120500.mp4`。同名があれば `_2`…)。

## 旧アルコール検知機の記録 (0.5.18〜。`host/src/legacy_alc.rs`)

拡張の `legacy_alc_read` (`docs/extension-messages.md`) から。Windows 7 向けの host にも入っている。

| 向き | type | 中身 |
|---|---|---|
| 拡張 → host | `legacy_alc_read` | `id`, `dir` (検知機の親フォルダ) |
| host → 拡張 | `legacy_alc_files` | `id`, `files: [{folder, date, data}]`, `skipped: [{folder, date, reason}]` |
| 拡張 → host | `legacy_alc_pick` | `id`, `dir` (最初に開く場所。空でよい) |
| host → 拡張 | `legacy_alc_picked` | `id`, `dir` (選んだ場所。取り消し・時間切れは null) |
| host → 拡張 | `legacy_alc_error` | `id`, `message` |

`legacy_alc_read`:

- 読むのは `<dir>/tdata`・`<dir>/tdata_old`・`<dir>` (0.5.19〜) の直下の `YYYYMMDD.dat` のうち、この PC の今日を含む 7 日分だけ。
  `folder` は `tdata` / `tdata_old` / `.` (`<dir>` の直下)、
  `data` は生のバイトの標準 base64 (host は中身を解かない)
- 読み取りだけで、検知機の書き込みを妨げない共有で開く。1 本 32KB を超えるもの・リンク・開けなかったものは読まずに `skipped` に理由を入れる
- `<dir>` の直下だけは `YYYYMMDD.datr` も読む (検知機の側で、今日の `.dat` が日が変わると `.datr` に名前が変わる)。同じ日に両方在れば両方返す。
  控えの `.bak`・`.bakr` は読まない
- 並びは新しい日から。同じ日の中は `tdata`・`tdata_old`・`.` の順
- 無いフォルダは飛ばす。`tdata` も `tdata_old` も無く、直下にも 7 日分のファイルが 1 本も無いとき、`dir` が無い・開けない・絶対パスでないときは
  `legacy_alc_error`。`dir` は共有フォルダ (`\\サーバー\共有\…`) でもよい
- 合計は 672KB (32KB × 21 本) まで。base64 で約 920KB になり、Chrome の 1 通の上限 (1MB) に収まる。超えたら新しい日を優先し、残りは `skipped`
- 中身 (氏名が入る) とフォルダのパスは、ログにも文言にも出さない

`legacy_alc_pick` (0.5.20〜。`host/src/legacy_pick.rs`):

- `SHBrowseForFolderW` の窓を別スレッドで、最前面・画面の真ん中に出す。Windows だけ (他では `legacy_alc_error`)
- 窓は PC で 1 つだけ (一時フォルダの `alc-cam-host-legacy-pick.lock` の排他ロック)。開いていれば `legacy_alc_error`
- 4 分半で `dir: null` を返す。拡張は答えを受けたら port を切り、host が終わって窓も消える。port が切れたとき (画面が閉じた等) も同じ

## Windows のログ (0.5.33〜。`host/src/win_log.rs`)

拡張の `windows_log_read` (`docs/extension-messages.md`) から。Windows 7 向けの host にも入っている。Windows だけ (他では `windows_log_error`)。

| 向き | type | 中身 |
|---|---|---|
| 拡張 → host | `windows_log_read` | `id`, `from_ms`, `to_ms` (UTC のミリ秒の整数。幅は 48 時間まで。host でも検める) |
| host → 拡張 | `windows_log` | `id`, `events: [{at_ms, provider, event_id, level, message}]` (新しい順), `truncated` |
| host → 拡張 | `windows_log_error` | `id`, `message` |

- 読むのは System ログだけで、`wevtapi` (`EvtQuery` ほか) で新しい順に読む (別スレッド。10 秒で打ち切り、読めた所までを `truncated: true` で返す)。
  Security・Application のログは読まない
- 返す送り元 (`provider`) は固定:
  - 電源・起動・ドライバ: `Microsoft-Windows-Kernel-Power`・`Microsoft-Windows-Power-Troubleshooter`・`Microsoft-Windows-Kernel-General`・
    `Microsoft-Windows-Kernel-PnP`・`Microsoft-Windows-UserPnp`・`Microsoft-Windows-DriverFrameworks-UserMode`・`EventLog`・
    `Service Control Manager` (文か値に usb を含む行だけ)
  - 名前に `usb` を含むもの
  - ネットワーク: `Tcpip`・`Microsoft-Windows-Dhcp-Client`・`Microsoft-Windows-NDIS`・`Microsoft-Windows-WLAN-AutoConfig`。
    `DNS-Client` は引いた先の名前が入るので読まない
- 上限は、絞った後で 500 件、JSON にして 700KB (Chrome の 1 通は 1MB)。超えたら新しい方を残して `truncated: true`
- `message` は説明の文。引けない送り元の行も捨てず、記録の値 (`名前=値` を `, ` でつないだもの) か空で返す
- PC の名前と利用者の欄は返さない。`message` の中の利用者のフォルダ (`\Users\<名前>`)・PC の名前 (`COMPUTERNAME` と行に書いてある名前)・
  利用者の名前 (`USERNAME`)・MAC アドレス (12 桁の 16 進も) は `***` にする。PC の名前を変えた記録 (`EventLog` の 6011) は `message` を空にする
- 中身はログにも文言にも出さない
- **USB の行が無い ≠ USB は止まっていない**。Windows 7 は USB シリアルの切断や無応答を System ログに普通は残さない (実機では未確認)。
  LAN のドライバは拾わないので、有線の抜けは分からないことが多い

## つながっている機械 (0.5.34〜。`host/src/usb_ports.rs`)

拡張の `usb_ports` (`docs/extension-messages.md`) から。Windows 7 向けの host にも入っている。Windows だけ (他では `usb_ports_error`)。

| 向き | type | 中身 |
|---|---|---|
| 拡張 → host | `usb_ports` | `id` |
| host → 拡張 | `usb_ports` | `id`, `ports: [{port, vid, pid, interface, name, problem}]` (取れない値は `null`) |
| host → 拡張 | `usb_ports_error` | `id`, `message` |

- 使うのは CfgMgr32 の 5 つだけ (どれも Windows 2000 から): `CM_Get_Device_ID_List_SizeW`・`CM_Get_Device_ID_ListW`・`CM_Locate_DevNodeW`・
  `CM_Get_DevNode_Status`・`CM_Get_DevNode_Registry_PropertyW`。読むだけで、ポートを開く・リセットはしない
- 返すのは、今つながっているもののうち次の 3 つ。`serialport` の一覧は問題のある機器を飛ばすので使わない
  - Ports クラスの全部
  - `USB\` で始まり VID が `303A` のもの全部
  - `USB\` で始まり問題の番号が 0 でないもの (状態を取れないものも)。記述子が読めない機械は `USB\VID_0000&PID_0000` で出るため
- `port` は表示名の `(COM5)` から、`vid`・`pid`・`interface` は機器の ID から取る。機器の ID とシリアル番号は、答えにもログにも文言にも出さない
- 1 台でも調べられなければ、欠けた一覧を返さずに `usb_ports_error` (調べている間に抜けた機器は飛ばす)
- **Windows 7 では、303A:1001 の Interface 0 以外の行が問題 28 (ドライバなし) でも正常な見込み** (実機では未確認)。COM の付く
  Interface 0 の行で判定する
- **一覧に出て問題 0 でも、機械が固まっていないとは言えない**。PC から見えているだけで、機械が答えるかは分からない

## 印刷 (0.5.22〜。`host/src/print.rs`)

拡張の `print_pdf` (`docs/extension-messages.md`) から。Windows 7 向けの host にも入っている。1 通の上限 (`MAX_IN`) はこのために 32MB
(0.5.21 までは 1MB)。

| 向き | type | 中身 |
|---|---|---|
| 拡張 → host | `print_pdf` | `id`, `printer` (`a.b.c.d` か `a.b.c.d:631`), `pdf_base64`, `job_name`, `sides` (0.5.23〜。`one-sided` / `two-sided-long-edge` / `two-sided-short-edge`。無ければ `one-sided`)、`fit` (0.5.24〜。boolean。無ければ `true`)、`protocol` (0.5.26〜。`ipp` / `lpr`。無ければ `ipp`。知らない値のメッセージは読めない) |
| host → 拡張 | `print_done` | `id`, `format` (0.5.25〜。送った document-format: `application/pdf` か `application/octet-stream (自動判別)`。LPR (0.5.26〜) は `LPR (application/pdf)`) |
| host → 拡張 | `print_error` | `id`, `message` |
| 拡張 → host | `printer_info` (0.5.27〜) | `id`, `printer` (`print_pdf` と同じ形) |
| host → 拡張 | `printer_info` (0.5.27〜) | `id`, `model` (`printer-make-and-model`。分からなければ `null`), `formats` (`document-format-supported`。分からなければ `[]`) |

- `printer` は拡張と同じ規則で確かめ直す (IPv4 のプライベート範囲・port は 631 だけ・ホスト名は不可)。違えば送らずに `print_error`
- `pdf_base64` を解いて先頭が `%PDF` でなければ `print_error`
- IPP/1.1 の Print-Job (operation 0x0002) を `http://<ip>:631/ipp/print` へ POST (`Content-Type: application/ipp`)。operation attributes は
  `attributes-charset` utf-8・`attributes-natural-language` en・`printer-uri` `ipp://<ip>/ipp/print`・`requesting-user-name` alc-cam・
  `job-name` (制御文字を除いて 255 バイトまで。空なら alc-cam)・`document-format` (下)。
  形は ippoan/alc-app-s3 の `crates/hub-core/src/printer.rs` の移植。その後ろに job attributes (0.5.23〜) の `sides` (keyword) を必ず付ける:
  受けた `sides` の値そのまま (無ければ `one-sided`。プリンターの既定に任せない)。知らない値のメッセージは読めない (`log` の「読めないメッセージ」)。
  0.5.22 の host は `sides` を読まずに `sides` 無しで送る
  0.5.24〜 は受けた `fit` が `true` (無いときも `true`) なら `sides` の後ろに `print-scaling` = `fit` (keyword) を付ける (用紙に合わせて縮小)。
  `false` なら付けない (プリンターの既定のまま)。boolean でない `fit` のメッセージは読めない。`ipp-attribute-fidelity` は付けないので、対応しない機種は無視して従来どおり刷る
- `document-format` (0.5.25〜): Print-Job の前に同じ URL へ Get-Printer-Attributes (0x000B、`requested-attributes` = `document-format-supported`
  (0.5.27〜 は 1setOf の 2 つ目 (名前の長さ 0) に `printer-make-and-model` も)、10 秒まで) を送り、`application/pdf` があれば `application/pdf`、無い・聞けなければ `application/octet-stream` (自動判別。0.5.24 までは常にこれで、PDF と見分けず白紙を出す機種があった)。使った形式は `print_done` の `format` と `print_error` の `message` の末尾「(形式: …)」に出す
- HTTP 200 で IPP の status-code が 0x0000〜0x00FF (successful-ok 系) なら `print_done`、それ以外は status を付けて `print_error`。
  答えは 100 秒まで待つ。redirect は辿らない
- LPR (0.5.26〜、`protocol` = `lpr`): Get-Printer-Attributes も `sides`・`fit` も使わず、`printer` と同じ IP の **515** へ TCP で
  LPR (RFC 1179) の 1 ジョブを送る (std の `TcpStream` だけ。繋ぐまで 10 秒、各段の読み書きは 100 秒まで):
  `\x02lp\n` (receive job、キュー `lp`) → ack → `\x02<len> cfA<job#3 桁>alc-cam\n` → ack → control file
  (`Halc-cam` / `Palc-cam` / `J<job_name>` / `ldfA<job#>alc-cam` (無加工で印字) / `UdfA<job#>alc-cam` / `N<job_name>`。各行 `\n`、
  `job_name` は制御文字を除いて 99 バイトまで・空なら alc-cam。バナー (`L`) は付けない) + `\x00` → ack →
  `\x03<PDF のバイト数> dfA<job#>alc-cam\n` → ack → PDF + `\x00` → ack。job# は時刻から作る 000〜999。
  ack (1 バイト) が 0 以外・答えの前に切れたら、どの段で何が返ったか (`LPR ack 0x..`) を付けて `print_error`。成功の `format` は `LPR (application/pdf)`。
  キュー名 `lp` は Canon のマニュアル (LPD/RAW での接続) にある LPD のキュー名 LP / SPOOL / DIRECT のうち、本体のスプールの設定に従うもの。
  送り元の port は RFC の 721〜731 に縛らない (OS が選ぶ)。片面両面・縮小はプリンターの既定のまま
- 送るのは別スレッド (配信中の host でも映像を止めない)。PDF の中身はログにも文言にも出さない
- 機種名 (0.5.27〜、`printer_info`): alc-app が機種ごとの共有の設定 (送り方・縮小・片面両面) を引くため。`printer` を `print_pdf` と同じ規則で
  確かめ (違えば何も送らずに `print_error`)、上と同じ Get-Printer-Attributes (10 秒まで) を 1 回送る。答えの `printer-make-and-model` の
  最初の値を `model` にする: textWithoutLanguage (0x41)・nameWithoutLanguage (0x42) はそのまま、textWithLanguage (0x35)・
  nameWithLanguage (0x36) は先頭の言語タグ (長さ 2 バイト + 値) を剥がした本文。前後の空白は落とし、空・それ以外の tag (no-value 等)・崩れた値は `null`。
  `formats` は `document-format-supported` の値をプリンターの答えの並びのまま。**繋がらない・HTTP 200 以外・IPP の status がエラー・答えが崩れている
  ときもエラーにせず** `model: null`・`formats: []` の `printer_info` を返す (印刷はできるかもしれないので、分からないだけとして扱う)。
  別スレッドで聞く (印刷と同じ)。`print_pdf` の動きと `print_done` の形は変わらない

## 携帯で点呼のビーコン (0.5.28〜。`host/src/phone_tenko.rs`)

点呼の画面がつながっている間、ビーコン (呼び) を出し続け、机の上の携帯の答えをまとめて返す (Refs ippoan/alc-app#1237)。
カメラの host とは別のプロセスで、拡張が画面の port 1 本につき 1 つ起動する。stdin が閉じたら電波を止めて終わる。
画面とやり取りする形 (`heard` の 1 件の中身など) は `docs/extension-messages.md` の「`phone-tenko`」。拡張はそのまま中継する。

電波 (BLE の広告、company 0xFFFF の manufacturer data):

| 向き | 中身 |
|---|---|
| 呼び (PC → 携帯) | `"ALCT"` 4B + 値 8B = 12B |
| 答え (携帯 → PC) | `"ALCR"` 4B + 状態 1B + 乱数 4B + 署名 12B = 21B |

- 21 バイトで `"ALCR"` から始まる物だけを数える。**署名の検算はしない** (鍵は host に来ない。サーバーの仕事)。電波のアドレスは読まない
- 同じ値の `beacon` は期限を延ばすだけ。違う値なら広告だけを差し替え、受信は続ける。`until_ms` を過ぎたら自分で止め、次の `beacon` を待つ
- 答えには、受けたときに出していた値を付ける。替えてから 15 秒は前の値も `prev_value` に付ける (携帯は 1 回に 8 秒答え続けるため)
- `state` は変わったときだけ。止まる理由は、値の期限切れ・Bluetooth がオフ (無い)・広告や受信の中断・10 秒たっても始まらない、を見分ける。
  期限切れのほかは 5 秒おきに出し直す
- スリープ: 巡 (0.1 秒ごと) の間に PC の時計が 30 秒以上飛んだら、受信ごと作り直して `state` の `message` で知らせる
- BLE は WinRT (`phone_tenko/win.rs`、`windows` crate)。Windows 7 向けの 32 ビット host には入れず (`phone_tenko/off.rs`)、
  `phone_tenko_status` に `supported: false`、`beacon` に `state` の `on: false` を返す
- BLE の扱いは ippoan/ble-presence-pc の `host/src/ble_windows.rs` (スマホでログイン) が元。直すときは両方を見る

## 録画の再生 (データチャネル `ptz` の `type: "rec"`、0.5.11〜。`host/src/rec.rs`)

カメラが IDIS の NVR のチャンネル (RTSP の path が `trackID=N`) のとき、見る側はそのカメラの録画を NVR から再生して見られる。
取り出し (MP4 で保存) の前に、まずその場で見るためのもの。映像は今の PeerConnection の映像のまま、**その見る人の分だけ**元を
NVR の録画に切り替える (`hub::Hub::set_rec`。他の見る人はライブのまま。カメラの音は再生中は流さない)。ライブに戻すと今の GOP から流し直す。
どちらの切り替えでも、見る人へ書く時刻は前の続きに付け替えて次のキーフレームから流す (受け手が古いフレームとして捨てない)。

NVR の宛先・ユーザー名・パスワードはこのカメラの RTSP の URL のもの (DirectIP は RTSP と同じアカウント、port 8016)、チャンネルは N。
拡張は関わらない。再生は NVR のミリ秒カウンタどおりの等倍で、録画の途切れは `cam_idis::fetch::Reader` が飛ばす (途切れは 200ms に詰める)。
見る人ごとに NVR への接続を 1 本持ち、ライブに戻す・離れる・頼んだ時刻から 6 時間先・録画の終わりで閉じる。Windows 7 向けの host には無い。

| 向き | 形 | いつ |
|---|---|---|
| host → 見る側 | `{"type":"rec","event":"caps","channel":3}` (IDIS) / `{"type":"rec","event":"caps","source":"sd"}` (SD、0.5.13〜) | チャネルが開いた直後と `hello`。SD は host が SD の一覧を読めた時にも居る全員へ送る。見る側はこれを見て「録画を見る」を出す |
| host → 見る側 | `{"type":"rec","event":"note","message":"…"}` | 待っている間の知らせ (SD のファイルを読み込み中など、0.5.13〜) |
| 見る側 → host | `{"type":"rec","action":"days"}` | 録画のある日 → `{"type":"rec","event":"days","days":["2026-12-10", …]}` (新しい順。このチャンネルに録画のある日だけ) |
| 見る側 → host | `{"type":"rec","action":"day","date":"2026-12-10"}` | その日の時間 → `{"type":"rec","event":"day","date":"2026-12-10","hours":[false, …, true, …]}` (24 個) |
| 見る側 → host | `{"type":"rec","action":"play","from":"2026-12-10T12:30[:00]"}` | 再生を始める → `{"type":"rec","event":"state","state":"playing","from":"2026-12-10 12:30:00"}`、以後 1 秒ごとに `{"type":"rec","event":"pos","time":"2026-12-10 12:30:01"}` |
| 見る側 → host | `{"type":"rec","action":"live"}` | ライブに戻す → `{"type":"rec","event":"state","state":"live"}` |
| host → 見る側 | `{"type":"rec","event":"state","state":"live","message":"…"}` | 再生が終わった (録画の終わり・NVR に繋がらない・ログインできない・まだ映像が繋がっていない)。映像はライブに戻る |
| host → 見る側 | `{"type":"rec","event":"error","message":"…"}` | 一覧の失敗・読めない頼み |

### TS-NS320W 系の SD 録画 (0.5.13〜。`host/src/rec_sd.rs`)

NVR のチャンネルでないカメラは、host がカメラの管理画面 (port 80、HTTP Digest、RTSP と同じアカウント) で SD の一覧
(`sdcard.cgi`) が読めたら、同じ `rec` で SD の録画を見られる (caps は `source: "sd"`)。手順は `cam_sd` (ingest の Worker と同じ。
スケジュール録画 `Schedule` だけ)。SD のファイルは約 4 分・約 100MB ごとの MP4 (moov は末尾) で `Range` が効かないので、
host は 1 本ずつ一時フォルダに丸ごと落としてから読む (最初の映像が出るまで、カメラの回線で 1 本落とす時間がかかる。その間は `note`)。

- 再生: 頭のファイルの `from` の直前のキーフレームから、映像のサンプルを Annex B にして (キーに SPS/PPS を付ける) 等倍で流す。
  次のファイルは流している間に裏で落とす。ファイルの間の空きと録画の無い時間は飛ばす。音は流さない
- 取り出し: 重なるファイルを落とし、`cam_mp4::plan_clip` で切ってつなぐ (再エンコードなし、音も入る)。名前は `<SD のカメラ名>_<開始>_<終了>.mp4`
- 書き込み途中 (`_!`) のファイルは使わない (今録っている 4 分は見られない)
- TS-NA230WP 系 (0.5.15〜): 種類のフォルダが `Event`、本体は `GET /playmp4.cgi?storage=sd&file=/<SD のパス>` (cf-flickr-cam-worker と同じ)。
  host は SD のいちばん上のフォルダのうち `Schedule` か `Event` を持つものを選び (拡張が `config` の `name` で渡すカメラ名を優先)、
  TS-NA230WP はいちばん上もカメラ名のフォルダも空で返すので、I-O DATA の決まりの名前 `<機種>-<IP の最後の数>` (例 `TS-NA230WP-48`) の
  `Event` / `Schedule` を直に聞いて見つける (0.5.16〜)。
  本体は `recdownload` (POST) と `playmp4.cgi` (GET) のうちうまくいった方を覚える
- カメラが HTTP で答えたのに SD が読めない (ログインできない・並びが違う) ときは、caps に `unavailable` (理由) を入れて出す
  (`{"type":"rec","event":"caps","source":"sd","unavailable":"…"}`。見る側は「録画: 使えません」と理由を出す)。HTTP で答えないカメラ (Tapo など) は何も出さない

時刻は録画機の時計 (`YYYY-MM-DD HH:MM:SS`)。0.5.10 までの host は `rec` を知らず黙って捨てる (`caps` も出さないので見る側はボタンを出さない)。

### 録画の取り出し (MP4 を見る側へ、0.5.12〜)

同じデータチャネルで、指定の時間帯を MP4 にして見る側へ直接送る (管理者の手元に保存する)。host は NVR から MP4 を一時フォルダに作り
(`cam_idis::fetch::fetch`。途切れは飛ばす)、できたら見出し (テキスト) → 中身 (バイナリ 16KB ずつ) → 終わり (テキスト) の順に流す。
SCTP に空きがある分だけ送り、受け取られなかった 1 通は次の巡に送り直す (`rec::Rec::pump`。映像の巡を止めないよう 1 巡 512KB まで)。
見る人ごとに 1 本 (新しく頼むと前のは止める)。1 回 2 時間まで。離れる・取り消すと一時ファイルを消す。

| 向き | 形 | いつ |
|---|---|---|
| 見る側 → host | `{"type":"rec","action":"download","from":"2026-12-10T12:00","to":"2026-12-10T12:05"}` | 取り出しを頼む → `{"type":"rec","event":"dl","state":"fetching","from","to","frames":0,"bytes":0}` |
| host → 見る側 | `{"type":"rec","event":"dl","state":"fetching","time","frames","bytes"}` | NVR から読んでいる途中 (約 1 秒分ごと) |
| host → 見る側 | `{"type":"rec","event":"dl","state":"sending","name":"CH1_20261210-120000_20261210-120500.mp4","size":1234567,"first","last","frames","gaps"}` | 作り終えた。この後にバイナリの中身が `size` バイト続く |
| host → 見る側 | (バイナリ) | MP4 の中身 (16KB ずつ、順に) |
| host → 見る側 | `{"type":"rec","event":"dl","state":"done"}` | 中身を送り終えた。見る側は組み立てて保存する |
| host → 見る側 | `{"type":"rec","event":"dl","state":"error","message":"…"}` | 失敗・取り消し (`取り消しました`) |
| 見る側 → host | `{"type":"rec","action":"download_cancel"}` | 取り出しを止める |

0.5.11 までの host は `download` を知らず `{"type":"rec","event":"error"}` を返す。
