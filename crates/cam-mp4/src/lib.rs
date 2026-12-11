//! MP4 を再エンコードせずに切ってつなぐ (カメラの約 4 分ごとの録画から、指定した時間帯の 1 本を作る)。
//!
//! 1. [`BoxHeader::parse`] で元ファイルの一番外の箱を辿り `moov` の場所を知る (カメラの録画は moov が末尾)
//! 2. [`parse_moov`] で目次を読み、トラックごとのサンプル (位置・大きさ・時刻・キーフレームか) に開く
//! 3. [`plan_clip`] に「各ファイルの開始時刻 + 目次」と時間帯を渡すと、出力の頭 (ftyp + moov + mdat の
//!    ヘッダ) と、元ファイルのどの区間をどの順で写せばよいか ([`CopyRange`]) が返る
//!
//! 出力は moov を前に置く (再生開始が速い)。映像は時間帯の頭の直前のキーフレームから始める
//! (そこから前は復号できないので)。元ファイルの区間はファイルごとに 1 つの連続した範囲で写し、
//! 目次の位置だけを付け替える (範囲の中に時間帯の外の音声が少し混ざっても、目次から外すので再生されない)。
//!
//! 想定外の形 (断片化 MP4・複数の sample description・編集リスト付き) は Err にする。

mod read;
mod write;

pub use read::{parse_moov, BoxHeader};

/// 読み取り・組み立ての失敗。文言はそのまま利用者に返してよい
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

pub(crate) fn err<T>(msg: impl Into<String>) -> Result<T, Error> {
    Err(Error(msg.into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Video,
    Audio,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    /// 元ファイルの先頭からの位置
    pub offset: u64,
    pub size: u32,
    /// 復号時刻 (トラックの timescale)
    pub dts: u64,
    pub duration: u32,
    /// 表示時刻 - 復号時刻 (ctts。B フレームが無ければ 0)
    pub cto: i32,
    pub sync: bool,
    /// 元ファイルでのチャンク番号 (0 始まり)。出力でのチャンクの切れ目に使う
    pub chunk: u32,
}

/// 目次の 1 トラック。箱は作り直さずに写すもの (stsd 等) を生のまま持つ
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub kind: Kind,
    pub timescale: u32,
    pub samples: Vec<Sample>,
    pub(crate) tkhd: Vec<u8>,
    pub(crate) mdhd: Vec<u8>,
    pub(crate) hdlr: Vec<u8>,
    /// vmhd / smhd
    pub(crate) media_header: Vec<u8>,
    pub(crate) dinf: Vec<u8>,
    pub(crate) stsd: Vec<u8>,
}

/// H.264 の復号の設定 (`stsd` の `avcC`)。サンプルは `nal_len` バイトの長さ + NAL の並び
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvcConfig {
    pub nal_len: usize,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

impl Track {
    /// 映像のトラックの `avcC` を読む (H.264 でなければ None)
    pub fn avc_config(&self) -> Option<AvcConfig> {
        let at = self.stsd.windows(4).position(|w| w == b"avcC")? + 4;
        let b = self.stsd.get(at..)?;
        let nal_len = usize::from(*b.get(4)? & 3) + 1;
        let mut i = 5;
        let take = |count_mask: u8, i: &mut usize| -> Option<Vec<Vec<u8>>> {
            let n = usize::from(*b.get(*i)? & count_mask);
            *i += 1;
            let mut out = Vec::with_capacity(n);
            for _ in 0..n {
                let len = usize::from(u16::from_be_bytes([*b.get(*i)?, *b.get(*i + 1)?]));
                out.push(b.get(*i + 2..*i + 2 + len)?.to_vec());
                *i += 2 + len;
            }
            Some(out)
        };
        let sps = take(0x1f, &mut i)?;
        let pps = take(0xff, &mut i)?;
        (!sps.is_empty() && !pps.is_empty()).then_some(AvcConfig { nal_len, sps, pps })
    }

    /// 1 サンプル (`nal_len` バイトの長さ + NAL の並び) → H.264 Annex B。`key` なら頭に SPS/PPS を付ける
    pub fn annex_b(cfg: &AvcConfig, sample: &[u8], key: bool) -> Vec<u8> {
        const SC: [u8; 4] = [0, 0, 0, 1];
        let mut out = Vec::with_capacity(sample.len() + 64);
        if key {
            for p in cfg.sps.iter().chain(&cfg.pps) {
                out.extend_from_slice(&SC);
                out.extend_from_slice(p);
            }
        }
        let mut i = 0;
        while i + cfg.nal_len <= sample.len() {
            let len = sample[i..i + cfg.nal_len].iter().fold(0usize, |a, &x| a << 8 | usize::from(x));
            i += cfg.nal_len;
            let Some(nal) = sample.get(i..i + len) else { break };
            out.extend_from_slice(&SC);
            out.extend_from_slice(nal);
            i += len;
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moov {
    pub tracks: Vec<Track>,
}

impl Moov {
    pub fn track(&self, kind: Kind) -> Option<&Track> {
        self.tracks.iter().find(|t| t.kind == kind)
    }
}

/// つなぐ元の 1 ファイル
pub struct Source<'a> {
    /// ファイルの開始時刻 (UNIX ms)。カメラのファイル名から出す
    pub start_ms: i64,
    pub moov: &'a Moov,
}

/// 元ファイル `source` (plan_clip に渡した順の番号) の `offset` から `len` バイトを写す
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyRange {
    pub source: usize,
    pub offset: u64,
    pub len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clip {
    /// 出力の頭 (ftyp + moov + mdat のヘッダ)。この直後に ranges を順に写せば 1 本になる
    pub head: Vec<u8>,
    pub ranges: Vec<CopyRange>,
    /// 出力全体の大きさ (head + ranges)
    pub total_len: u64,
    /// 実際に入った時間帯 (UNIX ms)。頭はキーフレームに寄るので、頼んだ from より少し前になりうる
    pub actual_from_ms: i64,
    pub actual_to_ms: i64,
}

/// 時間帯 `[from_ms, to_ms)` を `sources` (開始時刻の昇順) から切り出してつなぐ
pub fn plan_clip(sources: &[Source<'_>], from_ms: i64, to_ms: i64) -> Result<Clip, Error> {
    write::plan(sources, from_ms, to_ms)
}

#[cfg(test)]
mod avc_tests {
    use super::*;

    fn track_with_stsd(stsd: Vec<u8>) -> Track {
        Track {
            kind: Kind::Video,
            timescale: 90_000,
            samples: Vec::new(),
            tkhd: Vec::new(),
            mdhd: Vec::new(),
            hdlr: Vec::new(),
            media_header: Vec::new(),
            dinf: Vec::new(),
            stsd,
        }
    }

    #[test]
    fn reads_avcc_and_converts_samples() {
        // ... avc1 の後ろの avcC: version 1, profile, compat, level, 0xFF (長さ 4 バイト), SPS 1 本, PPS 1 本
        let mut stsd = b"....stsd....avc1....".to_vec();
        stsd.extend_from_slice(b"avcC");
        stsd.extend_from_slice(&[1, 0x42, 0, 0x1e, 0xff, 0xe1, 0, 3, 0x67, 0x42, 0x1e, 1, 0, 2, 0x68, 0xce]);
        let cfg = track_with_stsd(stsd).avc_config().unwrap();
        assert_eq!(cfg, AvcConfig { nal_len: 4, sps: vec![vec![0x67, 0x42, 0x1e]], pps: vec![vec![0x68, 0xce]] });

        let sample = [0, 0, 0, 2, 0x65, 0xaa, 0, 0, 0, 1, 0x06];
        assert_eq!(Track::annex_b(&cfg, &sample, false), [0, 0, 0, 1, 0x65, 0xaa, 0, 0, 0, 1, 0x06]);
        let key = Track::annex_b(&cfg, &sample, true);
        assert_eq!(&key[..7], &[0, 0, 0, 1, 0x67, 0x42, 0x1e]);
        assert_eq!(&key[7..13], &[0, 0, 0, 1, 0x68, 0xce]);
        // 長さが壊れていたらそこで止める
        assert_eq!(Track::annex_b(&cfg, &[0, 0, 0, 9, 1], false), Vec::<u8>::new());

        assert_eq!(track_with_stsd(b"mp4a".to_vec()).avc_config(), None);
    }
}
