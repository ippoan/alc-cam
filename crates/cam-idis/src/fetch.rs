//! 録画のある日・時間の一覧と、時間帯の取り出し (参考実装 idis-rec の main.rs の cmd_list / cmd_list_day /
//! next_recorded / cmd_fetch を、表示を外して関数にしたもの)

use std::collections::HashMap;
use std::io::{Read, Seek, Write};

use crate::proto;
use crate::session::{Granularity, RecTable, Session, CMD_GOTO, CMD_PLAY};
use crate::sink::Mp4Sink;

/// 録画一覧の列 (9) のうち、カメラとして扱う数 (RAY_DR_2208P は 8 チャンネル)
pub const MAX_CAMS: usize = 8;

/// 録画のある 1 日
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayRec {
    /// その日の 0 時 (IDIS 日時)
    pub day: u32,
    /// 録画のあるカメラ (0 始まり)
    pub cams: Vec<u32>,
}

fn cams_at(t: &RecTable, row: usize) -> Vec<u32> {
    (0..MAX_CAMS).filter(|&c| t.has(row, c)).map(|c| c as u32).collect()
}

/// 録画のある日の一覧 (古い順)。月単位の一覧を最古から 12 か月ずつ読む
pub fn list_days<S: Read + Write>(s: &mut Session<S>) -> Result<Vec<DayRec>, String> {
    let mut start = None;
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for _ in 0..100 {
        let (tables, status) = s.rec_tables(Granularity::Month, start, 12).map_err(|e| e.to_string())?;
        let mut last = None;
        for t in tables {
            last = Some(t.time);
            if seen.contains(&t.time) {
                continue;
            }
            seen.push(t.time);
            for day in 1..=31usize {
                let cams = if day < t.rows() { cams_at(&t, day) } else { Vec::new() };
                if !cams.is_empty() {
                    let d = proto::pack_time((t.time >> 26) + 1970, (t.time >> 22) & 15, day as u32, 0, 0, 0);
                    out.push(DayRec { day: d, cams });
                }
            }
        }
        let Some(l) = last else { break };
        if status == 2 {
            break;
        }
        // 次の月から
        start = Some(proto::month_start(proto::add_secs(proto::month_start(l), 32 * 86_400)));
    }
    out.sort_by_key(|d| d.day);
    out.dedup_by_key(|d| d.day);
    Ok(out)
}

/// 指定日の 0〜23 時それぞれで録画のあるカメラ。その日に録画が無ければ None
pub fn list_day<S: Read + Write>(s: &mut Session<S>, day: u32) -> Result<Option<Vec<Vec<u32>>>, String> {
    let Some(t) = s.day_table(day).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    Ok(Some((0..24).map(|h| cams_at(&t, h)).collect()))
}

/// `c` 以降で、カメラ `cam` の録画がある最初の時刻（時単位の一覧で判断）
fn next_recorded<S: Read + Write>(
    s: &mut Session<S>,
    cache: &mut HashMap<u32, Option<RecTable>>,
    mut c: u32,
    cam: u32,
    to: u32,
) -> Result<Option<u32>, String> {
    for _ in 0..400 {
        if c > to {
            return Ok(None);
        }
        let day = proto::day_start(c);
        if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(day) {
            e.insert(s.day_table(day).map_err(|e| e.to_string())?);
        }
        if let Some(Some(t)) = cache.get(&day) {
            for h in proto::hour_of(c)..24 {
                if t.has(h, cam as usize) {
                    return Ok(Some(if h == proto::hour_of(c) { c } else { proto::add_secs(day, h as i64 * 3600) }));
                }
            }
        }
        c = proto::add_secs(day, 86_400);
    }
    Ok(None)
}

/// 時間帯の頭から順に読んだ 1 フレーム (H.264 Annex B。IDIS の前置きは外してある)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub time: u32,
    /// NVR のミリ秒カウンタ
    pub ms: u32,
    /// IDR を含む (最初の 1 枚は必ず SPS か IDR を含む)
    pub key: bool,
    pub es: Vec<u8>,
    pub size: (u32, u32),
}

/// カメラ `cam` の `[from, to]` を頭から順に読む。録画の途切れ (フレームが返らない) は 10〜640 秒ずつ進め、
/// 時単位の一覧で録画の無い時間帯を飛ばす。最初のキーフレームより前は捨てる。取り出し ([`fetch`]) と再生 (host) が使う
pub struct Reader {
    cam: u32,
    from: u32,
    to: u32,
    cur: (u32, u32, u32),
    cache: HashMap<u32, Option<RecTable>>,
    started: bool,
    empty_streak: u32,
    done: bool,
    /// NVR が付けているカメラ名 (最初のフレームから)
    pub name: Option<String>,
}

impl Reader {
    /// `from` 以降の録画のある最初の時刻へ寄せ、Goto と再生を送る。範囲に録画が無ければ Err
    pub fn start<S: Read + Write>(s: &mut Session<S>, cam: u32, from: u32, to: u32) -> Result<Reader, String> {
        if cam as usize >= MAX_CAMS {
            return Err(format!("カメラは 0〜{} です", MAX_CAMS - 1));
        }
        if to <= from {
            return Err("終わりは始まりより後にしてください".into());
        }
        let mut cache = HashMap::new();
        let Some(start) = next_recorded(s, &mut cache, from, cam, to)? else {
            return Err(format!("カメラ {cam} の {} 〜 {} に録画がありません", proto::fmt_time(from), proto::fmt_time(to)));
        };
        s.ctrl(CMD_GOTO, start).map_err(|e| e.to_string())?;
        s.ctrl(CMD_PLAY, start).map_err(|e| e.to_string())?;
        Ok(Reader { cam, from, to, cur: (1, start, 0), cache, started: false, empty_streak: 0, done: false, name: None })
    }

    /// 読んでいる所 (次に頼むカーソルの時刻)
    pub fn position(&self) -> u32 {
        self.cur.1
    }

    /// 次の約 1 秒分。途切れを飛ばした回は空。終わり (`to` を過ぎた・この先に録画が無い) なら None
    pub fn next_batch<S: Read + Write>(&mut self, s: &mut Session<S>) -> Result<Option<Vec<Frame>>, String> {
        if self.done || self.cur.1 > self.to {
            return Ok(None);
        }
        let frames = s.pull(self.cam, self.cur).map_err(|e| format!("フレーム取得失敗: {e}"))?;
        let before = self.cur;
        let mut out = Vec::new();
        for f in &frames {
            if f.time > self.to {
                self.done = true;
                break;
            }
            self.cur = f.cursor;
            if self.name.is_none() {
                self.name.clone_from(&f.name);
            }
            if f.time < self.from {
                continue;
            }
            let Some(st) = proto::h264_start(&f.blob) else { continue };
            let es = &f.blob[st..];
            let nt = proto::nal_types(es);
            if !self.started {
                if !nt.iter().any(|&x| x == 7 || x == 5) {
                    continue; // 最初のキーフレームまで捨てる
                }
                self.started = true;
            }
            out.push(Frame { time: f.time, ms: f.ms, key: nt.contains(&5), es: es.to_vec(), size: f.size });
        }
        // 何も返らない／進まない＝録画の途切れ。少しずつ先へ進め、録画のない時間帯は一覧で飛ばす
        if self.cur == before && !self.done {
            self.empty_streak += 1;
            let step = 10i64 << (self.empty_streak - 1).min(6); // 10 秒〜640 秒
            let cand = proto::add_secs(self.cur.1, step);
            match next_recorded(s, &mut self.cache, cand, self.cam, self.to)? {
                Some(n) => self.cur = (1, n, 0),
                None => self.done = true,
            }
        } else {
            self.empty_streak = 0;
        }
        Ok(Some(out))
    }
}

/// 取り出しの途中経過 (フレーム要求 1 回 = 約 1 秒分ごと)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    /// 書いた最後のフレームの時刻 (まだ無ければ開始時刻)
    pub time: u32,
    pub frames: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// NVR が付けているカメラ名 (無ければ None)
    pub name: Option<String>,
    pub size: (u32, u32),
    pub first: u32,
    pub last: u32,
    pub frames: u64,
    pub keyframes: u64,
    /// 5 秒を超える途切れの数
    pub gaps: u32,
    pub bytes: u64,
}

/// 途中で止めた (`on_progress` が false を返した)
pub const CANCELLED: &str = "取り消しました";

/// カメラ `cam` の `[from, to]` を MP4 にして `out` へ書く。録画の途切れは飛ばす ([`Reader`])。
/// `on_progress` が false を返したら [`CANCELLED`] で止める (書きかけの `out` は呼ぶ側で捨てる)
pub fn fetch<S: Read + Write, W: Write + Seek>(
    s: &mut Session<S>,
    cam: u32,
    from: u32,
    to: u32,
    out: W,
    on_progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<(Summary, W), String> {
    let mut r = Reader::start(s, cam, from, to)?;
    let mut sink = Mp4Sink::new(out);
    let mut sum = Summary { name: None, size: (0, 0), first: 0, last: 0, frames: 0, keyframes: 0, gaps: 0, bytes: 0 };
    while let Some(batch) = r.next_batch(s)? {
        for f in &batch {
            if sum.frames == 0 {
                sum.first = f.time;
                sum.size = f.size;
            } else if proto::to_secs(f.time) - proto::to_secs(sum.last) > 5 {
                sum.gaps += 1;
            }
            if f.key {
                sum.keyframes += 1;
            }
            sink.push(&f.es, f.ms, f.size)?;
            sum.frames += 1;
            sum.bytes += f.es.len() as u64;
            sum.last = f.time;
        }
        let p = Progress { time: if sum.frames > 0 { sum.last } else { r.position().max(from) }, frames: sum.frames, bytes: sum.bytes };
        if !on_progress(&p) {
            return Err(CANCELLED.into());
        }
    }
    if sum.frames == 0 {
        return Err("フレームを 1 枚も取得できませんでした".into());
    }
    sum.name = r.name.clone();
    let out = sink.finish()?;
    Ok((sum, out))
}
