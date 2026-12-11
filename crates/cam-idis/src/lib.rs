//! IDIS の NVR (DirectIP、TCP 8016、平文) から録画を取り出す。
//!
//! - [`tlv`] — メッセージの TLV 木 (読み書き)
//! - [`proto`] — フレーム (`"(6" + type + len + payload`)・キャプチャ由来の要求テンプレート・IDIS 日時・H.264 の NAL 分割
//! - [`session`] — ハンドシェイク (hello → 0x14)・ログイン (0x01 → 0x03)・再生制御 (0xb3)・
//!   フレーム要求 (0xab → 0xac … 0xad)・録画一覧 (0xaf → 0xb0 … 0xb1)
//! - [`fetch`] — 録画のある日・時間の一覧と、時間帯の取り出し (途切れは 10〜640 秒ずつ進め、時単位の一覧で録画のない時間帯を飛ばす)
//! - [`sink`] — 取り出したフレームを MP4 にする (再エンコードなし)
//!
//! ソケットとファイルは持たない: [`session::Session`] は `Read + Write`、[`sink::Mp4Sink`] は `Write + Seek` を受け取る。
//! 実機 (RAY_DR_2208P、FW 2.2.0) で確かめた参考実装は非公開の ippoan/idis-rec。
//!
//! 注意: ログインはパスワードの SHA-256 を平文で送る。8016 番を社内 LAN の外に出さない。

pub mod fetch;
pub mod proto;
pub mod session;
pub mod sink;
pub mod tlv;
