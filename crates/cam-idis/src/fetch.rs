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

/// カメラ `cam` の `[from, to]` を MP4 にして `out` へ書く。録画の途切れは飛ばす。
/// `on_progress` が false を返したら [`CANCELLED`] で止める (書きかけの `out` は呼ぶ側で捨てる)
pub fn fetch<S: Read + Write, W: Write + Seek>(
    s: &mut Session<S>,
    cam: u32,
    from: u32,
    to: u32,
    out: W,
    on_progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<(Summary, W), String> {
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

    let mut sink = Mp4Sink::new(out);
    let mut cur = (1u32, start, 0u32);
    let mut sum = Summary { name: None, size: (0, 0), first: 0, last: 0, frames: 0, keyframes: 0, gaps: 0, bytes: 0 };
    let mut started = false;
    let mut empty_streak = 0u32;

    'outer: while cur.1 <= to {
        let frames = s.pull(cam, cur).map_err(|e| format!("フレーム取得失敗: {e}"))?;
        let before = cur;
        for f in &frames {
            if f.time > to {
                break 'outer;
            }
            cur = f.cursor;
            if sum.name.is_none() {
                sum.name.clone_from(&f.name);
                sum.size = f.size;
            }
            if f.time < from {
                continue;
            }
            let Some(st) = proto::h264_start(&f.blob) else { continue };
            let es = &f.blob[st..];
            let nt = proto::nal_types(es);
            if !started {
                if !nt.iter().any(|&x| x == 7 || x == 5) {
                    continue; // 最初のキーフレームまで捨てる
                }
                started = true;
                sum.first = f.time;
            } else if proto::to_secs(f.time) - proto::to_secs(sum.last) > 5 {
                sum.gaps += 1;
            }
            if nt.contains(&5) {
                sum.keyframes += 1;
            }
            sink.push(es, f.ms, f.size)?;
            sum.frames += 1;
            sum.bytes += es.len() as u64;
            sum.last = f.time;
        }

        let p = Progress { time: if started { sum.last } else { cur.1.max(from) }, frames: sum.frames, bytes: sum.bytes };
        if !on_progress(&p) {
            return Err(CANCELLED.into());
        }

        // 何も返らない／進まない＝録画の途切れ。少しずつ先へ進め、録画のない時間帯は一覧で飛ばす
        if cur == before {
            empty_streak += 1;
            let step = 10i64 << (empty_streak - 1).min(6); // 10 秒〜640 秒
            let cand = proto::add_secs(cur.1, step);
            match next_recorded(s, &mut cache, cand, cam, to)? {
                Some(n) => cur = (1, n, 0),
                None => break,
            }
            continue;
        }
        empty_streak = 0;
    }
    if sum.frames == 0 {
        return Err("フレームを 1 枚も取得できませんでした".into());
    }
    let out = sink.finish()?;
    Ok((sum, out))
}
