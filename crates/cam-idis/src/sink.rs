//! 取り出したフレーム (H.264 Annex B) を MP4 に書く (再エンコードなし)。
//! 時刻は NVR のミリ秒カウンタの差。録画の途切れで 1 枚が長く止まって見えないよう、差が大きすぎるときは直前の長さを使う。

use std::io::{Seek, Write};

use bytes::Bytes;
use mp4::{AvcConfig, MediaConfig, Mp4Config, Mp4Sample, Mp4Writer, TrackConfig, TrackType};

use crate::proto;

/// 1 フレームの表示時間の上限（録画の途切れで止まって見えないようにする）
const MAX_FRAME_MS: u32 = 1000;
/// 前後のフレームから長さがわからないときの既定値（5fps）
const DEFAULT_FRAME_MS: u32 = 200;

struct Pending {
    ms: u32,
    sync: bool,
    data: Vec<u8>,
}

pub struct Mp4Sink<W: Write + Seek> {
    out: Option<W>,
    writer: Option<Mp4Writer<W>>,
    pending: Option<Pending>,
    total: u64,
    last_dur: u32,
}

impl<W: Write + Seek> Mp4Sink<W> {
    pub fn new(out: W) -> Self {
        Mp4Sink { out: Some(out), writer: None, pending: None, total: 0, last_dur: DEFAULT_FRAME_MS }
    }

    /// `es`: Annex-B の 1 フレーム, `ms`: NVR のミリ秒カウンタ, `size`: 解像度。
    /// SPS と PPS が来るまでのフレームは捨てる
    pub fn push(&mut self, es: &[u8], ms: u32, size: (u32, u32)) -> Result<(), String> {
        let nals = proto::split_nals(es);
        if self.writer.is_none() {
            let sps = nals.iter().find(|n| n[0] & 0x1f == 7);
            let pps = nals.iter().find(|n| n[0] & 0x1f == 8);
            let (Some(sps), Some(pps)) = (sps, pps) else {
                return Ok(());
            };
            let out = self.out.take().ok_or("MP4 の出力先がない")?;
            let brand = |s: &str| str::parse(s).map_err(|e| format!("{e}"));
            let cfg = Mp4Config {
                major_brand: brand("isom")?,
                minor_version: 512,
                compatible_brands: vec![brand("isom")?, brand("iso2")?, brand("avc1")?, brand("mp41")?],
                timescale: 1000,
            };
            let mut w = Mp4Writer::write_start(out, &cfg).map_err(|e| format!("MP4 開始失敗: {e}"))?;
            w.add_track(&TrackConfig {
                track_type: TrackType::Video,
                timescale: 1000,
                language: "und".into(),
                media_conf: MediaConfig::AvcConfig(AvcConfig {
                    width: u16::try_from(size.0).unwrap_or(0),
                    height: u16::try_from(size.1).unwrap_or(0),
                    seq_param_set: sps.to_vec(),
                    pic_param_set: pps.to_vec(),
                }),
            })
            .map_err(|e| format!("MP4 トラック追加失敗: {e}"))?;
            self.writer = Some(w);
        }

        // AVCC（4 バイト長＋NAL）。SPS/PPS は avcC に入っているので除く。AUD も不要
        let mut data = Vec::with_capacity(es.len());
        let mut sync = false;
        for n in &nals {
            let t = n[0] & 0x1f;
            if matches!(t, 7..=9) {
                continue;
            }
            if t == 5 {
                sync = true;
            }
            data.extend_from_slice(&(n.len() as u32).to_be_bytes());
            data.extend_from_slice(n);
        }
        if data.is_empty() {
            return Ok(());
        }
        if let Some(p) = self.pending.take() {
            let d = ms.wrapping_sub(p.ms);
            let dur = if d == 0 || d > MAX_FRAME_MS { self.last_dur } else { d };
            self.write(p, dur)?;
            self.last_dur = dur;
        }
        self.pending = Some(Pending { ms, sync, data });
        Ok(())
    }

    fn write(&mut self, p: Pending, dur: u32) -> Result<(), String> {
        let w = self.writer.as_mut().ok_or("MP4 未開始")?;
        let sample = Mp4Sample { start_time: self.total, duration: dur, rendering_offset: 0, is_sync: p.sync, bytes: Bytes::from(p.data) };
        w.write_sample(1, &sample).map_err(|e| format!("MP4 書き込み失敗: {e}"))?;
        self.total += u64::from(dur);
        Ok(())
    }

    /// 目次 (moov) を書いて閉じ、出力先を返す
    pub fn finish(mut self) -> Result<W, String> {
        if self.writer.is_none() {
            return Err("SPS/PPS が見つからず MP4 を作れませんでした".into());
        }
        if let Some(p) = self.pending.take() {
            let d = self.last_dur;
            self.write(p, d)?;
        }
        let mut w = self.writer.take().ok_or("MP4 未開始")?;
        w.write_end().map_err(|e| format!("MP4 終了処理失敗: {e}"))?;
        let mut out = w.into_writer();
        out.flush().map_err(|e| format!("書き込み失敗: {e}"))?;
        Ok(out)
    }
}
