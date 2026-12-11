//! ログイン済みのセッションと、各要求（再生制御・フレーム・録画一覧）

use std::io::{Read, Write};

use sha2::{Digest, Sha256};

use crate::proto::{self, t, Conn, Msg, ProtoError, Template};
use crate::tlv::{self, Node};

const HELLO: &[u8] = include_bytes!("tpl/hello.bin");
const TPL_AB: &[u8] = include_bytes!("tpl/tpl_ab.bin");
const TPL_GOTO: &[u8] = include_bytes!("tpl/tpl_b3goto.bin");
const TPL_PLAY: &[u8] = include_bytes!("tpl/tpl_b3play.bin");
const TPL_AF: &[u8] = include_bytes!("tpl/tpl_af.bin");

const T_REC_TABLE: u16 = 0xb0;
const T_REC_TABLE_END: u16 = 0xb1;

/// フレーム要求のモード（キャプチャから判明）: 2 = カーソルより後を順方向に
const MODE_FORWARD: u32 = 2;
pub const CMD_PLAY: u32 = 2;
pub const CMD_GOTO: u32 = 3;

/// 録画一覧の粒度
#[derive(Clone, Copy)]
pub enum Granularity {
    /// 1 応答 = 1 か月。33 行（日 0..32）× 9 列（カメラ）
    Month = 2,
    /// 1 応答 = 1 日。25 行（時 0..24）× 9 列（カメラ）
    Day = 1,
}

pub const TABLE_COLS: usize = 9;

pub struct RecTable {
    /// 月初または日の 0 時（IDIS 日時）
    pub time: u32,
    pub bitmap: Vec<u8>,
}

impl RecTable {
    pub fn has(&self, row: usize, cam: usize) -> bool {
        cam < TABLE_COLS && self.bitmap.get(row * TABLE_COLS + cam).is_some_and(|&v| v != 0)
    }
    pub fn rows(&self) -> usize {
        self.bitmap.len() / TABLE_COLS
    }
}

/// 1 枚分のフレーム
pub struct Frame {
    pub time: u32,
    /// NVR のミリ秒カウンタ
    pub ms: u32,
    /// 次の要求に使うカーソル
    pub cursor: (u32, u32, u32),
    pub name: Option<String>,
    pub size: (u32, u32),
    /// IDIS ヘッダ込みのフレーム本体
    pub blob: Vec<u8>,
}

fn le_bytes_u32(b: &[u8]) -> u32 {
    b.iter().rev().fold(0u32, |x, &y| x << 8 | u32::from(y))
}

impl Frame {
    fn from_tree(tr: &[Node]) -> Option<Frame> {
        let time = tlv::get_u32(tr, &[4, 2, 2])?;
        let flag = tlv::get_u32(tr, &[4, 2, 1, 1]).unwrap_or(1);
        let ct = tlv::get_u32(tr, &[4, 2, 1, 2, 1]).unwrap_or(time);
        let ms = tlv::get_u32(tr, &[4, 2, 1, 3]).unwrap_or(0);
        let name = tlv::get_bytes(tr, &[4, 2, 13, 2]).map(|n| String::from_utf8_lossy(n).into_owned());
        let w = tlv::get_bytes(tr, &[4, 2, 11]).map(le_bytes_u32).unwrap_or(0);
        let h = tlv::get_bytes(tr, &[4, 2, 12]).map(le_bytes_u32).unwrap_or(0);
        let blob = tlv::get_bytes(tr, &[4, 2, 14, 2])?.to_vec();
        Some(Frame { time, ms, cursor: (flag, ct, ms.wrapping_add(1)), name, size: (w, h), blob })
    }
}

pub struct Session<S> {
    c: Conn<S>,
    seq: u32,
    pub verbose: bool,
    pub server_info: Vec<String>,
}

/// 文字列らしい部分を拾う（機種名やバージョンの表示用）
fn ascii_runs(b: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for &c in b.iter().chain(std::iter::once(&0u8)) {
        if (0x20..0x7f).contains(&c) {
            cur.push(c);
        } else {
            if cur.len() >= 4 {
                out.push(String::from_utf8_lossy(&cur).into_owned());
            }
            cur.clear();
        }
    }
    out
}

/// パスワード → ログインに送る SHA-256 (大文字 16 進 64 桁)
pub fn password_hash(password: &str) -> String {
    Sha256::digest(password.as_bytes()).iter().map(|b| format!("{b:02X}")).collect()
}

/// 16 進 64 桁 (大小どちらでも) か。設定ファイルに置いたハッシュを確かめる
pub fn is_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())
}

impl<S: Read + Write> Session<S> {
    /// ハンドシェイクまで（認証なし）。`stream` は NVR の 8016 番へ繋いだもの (読みのタイムアウトは呼ぶ側で)
    pub fn open(stream: S, verbose: bool) -> Result<Session<S>, ProtoError> {
        let mut c = Conn::new(stream);
        c.send_raw(HELLO)?;
        let m = c.recv()?;
        if m.typ != t::SERVER_HELLO {
            return Err(ProtoError::Bad(format!("最初の応答が 0x{:x}（0x14 のはず）", m.typ)));
        }
        Ok(Session { c, seq: 1, verbose, server_info: ascii_runs(m.payload()) })
    }

    /// `hash`: パスワードの SHA-256（大文字 16 進 64 桁）。戻り値は応答コード
    pub fn login(&mut self, user: &str, hash: &str) -> Result<u32, ProtoError> {
        let u = user.as_bytes();
        if u.len() > 15 {
            return Err(ProtoError::Bad("ユーザー名が長すぎる（15 文字まで）".into()));
        }
        let mut payload = vec![0u8; 16];
        payload[..u.len()].copy_from_slice(u);
        payload.extend_from_slice(hash.as_bytes());
        self.c.send_raw(&proto::frame(t::LOGIN, &payload))?;
        let m = self.c.recv()?;
        if m.typ != t::LOGIN_REPLY {
            return Err(ProtoError::Bad(format!("ログイン応答が 0x{:x}（0x03 のはず）", m.typ)));
        }
        Ok(m.payload().get(..4).map_or(0, le_bytes_u32))
    }

    fn next_seq(&mut self) -> u32 {
        self.seq += 1;
        self.seq
    }

    fn skip(&self, m: &Msg) {
        if self.verbose {
            eprintln!("  (0x{:x} {} バイトを読み飛ばし)", m.typ, m.raw.len());
        }
    }

    /// ログインして、応答コードが成功 (0xffffffff) でなければ Err。`hash` は [`password_hash`] の形
    pub fn login_ok(&mut self, user: &str, hash: &str) -> Result<(), ProtoError> {
        match self.login(user, &hash.to_ascii_uppercase())? {
            0xffff_ffff => Ok(()),
            code => Err(ProtoError::Bad(format!("ログインできません (応答コード 0x{code:08x}。ユーザー名かパスワードが違う可能性)"))),
        }
    }

    pub fn ctrl(&mut self, cmd: u32, time: u32) -> Result<(), ProtoError> {
        let mut tp = Template::from_raw(if cmd == CMD_PLAY { TPL_PLAY } else { TPL_GOTO })?;
        let seq = self.next_seq();
        tlv::set_u32(&mut tp.tree, &[1, 2], seq)?;
        tlv::set_u32(&mut tp.tree, &[1, 3], cmd)?;
        tlv::set_u32(&mut tp.tree, &[1, 6, 1], 1)?;
        tlv::set_u32(&mut tp.tree, &[1, 6, 2, 1], time)?;
        tlv::set_u32(&mut tp.tree, &[1, 6, 3], 0)?;
        self.c.send_raw(&tp.encode())?;
        if self.verbose {
            eprintln!("  -> 0xb3 seq={seq} cmd={cmd} t={}", proto::fmt_time(time));
        }
        Ok(())
    }

    /// フレーム要求を 1 回送り、完了（0xad）までのフレームを返す。カーソルより後の約 1 秒分が来る
    pub fn pull(&mut self, cam: u32, cur: (u32, u32, u32)) -> Result<Vec<Frame>, ProtoError> {
        let mut tp = Template::from_raw(TPL_AB)?;
        let id = self.next_seq();
        tlv::set_u32(&mut tp.tree, &[1, 3], id)?;
        tlv::set_u32(&mut tp.tree, &[1, 4], MODE_FORWARD)?;
        tlv::set_u32(&mut tp.tree, &[1, 5], cam)?;
        tlv::set_u32(&mut tp.tree, &[1, 6, 1], cur.0)?;
        tlv::set_u32(&mut tp.tree, &[1, 6, 2, 1], cur.1)?;
        tlv::set_u32(&mut tp.tree, &[1, 6, 3], cur.2)?;
        tlv::set_u32(&mut tp.tree, &[1, 7], 0)?;
        self.c.send_raw(&tp.encode())?;
        let mut frames = Vec::new();
        loop {
            let m = self.c.recv()?;
            match m.typ {
                t::FRAME => {
                    let tree = m.tree()?;
                    if tlv::get_u32(&tree, &[1]) == Some(id) {
                        if let Some(f) = Frame::from_tree(&tree) {
                            frames.push(f);
                        }
                    }
                }
                t::FRAME_DONE if tlv::get_u32(&m.tree()?, &[1]) == Some(id) => return Ok(frames),
                _ => self.skip(&m),
            }
        }
    }

    /// 録画一覧を `start` から最大 `count` 件（月または日）。`start=None` なら最古から
    pub fn rec_tables(&mut self, g: Granularity, start: Option<u32>, count: u32) -> Result<(Vec<RecTable>, u32), ProtoError> {
        let mut tp = Template::from_raw(TPL_AF)?;
        let id = self.next_seq();
        tlv::set_u32(&mut tp.tree, &[1, 2], id)?;
        tlv::set_u32(&mut tp.tree, &[1, 3], g as u32)?;
        match start {
            Some(st) => {
                tlv::set_u32(&mut tp.tree, &[1, 4], 2)?;
                tlv::set_u32(&mut tp.tree, &[1, 6, 1], 1)?;
                tlv::set_u32(&mut tp.tree, &[1, 6, 2, 1], st)?;
            }
            None => {
                // キャプチャで「最初から」を要求していたときの値
                tlv::set_u32(&mut tp.tree, &[1, 4], 0)?;
                tlv::set_u32(&mut tp.tree, &[1, 6, 1], 0xffff_ffff)?;
                tlv::set_u32(&mut tp.tree, &[1, 6, 2, 1], 54_632_317)?;
            }
        }
        tlv::set_u32(&mut tp.tree, &[1, 7], count)?;
        self.c.send_raw(&tp.encode())?;
        let mut out = Vec::new();
        loop {
            let m = self.c.recv()?;
            match m.typ {
                T_REC_TABLE => {
                    let tr = m.tree()?;
                    if tlv::get_u32(&tr, &[1]) != Some(id) {
                        continue;
                    }
                    let (Some(time), Some(bm)) = (tlv::get_u32(&tr, &[2, 3, 2, 1]), tlv::get_bytes(&tr, &[2, 4, 2])) else {
                        continue;
                    };
                    out.push(RecTable { time, bitmap: bm.to_vec() });
                }
                T_REC_TABLE_END => {
                    let tr = m.tree()?;
                    if tlv::get_u32(&tr, &[1]) == Some(id) {
                        // status: 2 = これ以上なし（キャプチャより）
                        return Ok((out, tlv::get_u32(&tr, &[2]).unwrap_or(2)));
                    }
                }
                _ => self.skip(&m),
            }
        }
    }

    /// 指定日の「時 × カメラ」表。その日に録画がなければ None
    pub fn day_table(&mut self, day: u32) -> Result<Option<RecTable>, ProtoError> {
        let day = proto::day_start(day);
        let (tables, _) = self.rec_tables(Granularity::Day, Some(day), 1)?;
        Ok(tables.into_iter().find(|t| proto::day_start(t.time) == day))
    }
}
