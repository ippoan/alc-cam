//! 偽の NVR (テストと examples/fake_nvr.rs が使う)。1 秒に 1 枚、カメラ 0 だけ、2026-12-10 の
//! 12:00:00〜09・12:00:40〜44・14:00:00〜02 に録画がある (月の一覧ではカメラ 2 にも印)。
//! 応答の木の形は参考実装 (ippoan/idis-rec) が読んでいるパスに合わせる。
#![allow(dead_code)]

use std::collections::{BTreeSet, VecDeque};
use std::io::{self, Read, Write};

use cam_idis::proto::{self, Template};
use cam_idis::tlv::{self, Node};

fn v32(tag: u8, v: u32) -> Node {
    Node::Value { tag, typ: 7, data: v.to_le_bytes().to_vec() }
}
fn vb(tag: u8, data: &[u8]) -> Node {
    Node::Value { tag, typ: 1, data: data.to_vec() }
}
fn c(tag: u8, children: Vec<Node>) -> Node {
    Node::Container { tag, children }
}

/// TLV の応答 1 通 (前置き 26 バイト + root + 木)
fn msg(typ: u16, tree: &[Node]) -> Vec<u8> {
    const ROOT: usize = 8 + 26 + 4;
    let mut payload = vec![0u8; 26];
    payload[..4].copy_from_slice(&proto::PREFIX_TAG);
    payload.extend_from_slice(&(ROOT as u32).to_le_bytes());
    tlv::write_list(tree, ROOT, &mut payload);
    proto::frame(typ, &payload)
}

pub fn t(h: u32, m: u32, s: u32) -> u32 {
    proto::pack_time(2026, 12, 10, h, m, s)
}

/// 1 秒に 1 枚。録画のある秒の集合を持ち、要求に答える
pub struct FakeNvr {
    rec: BTreeSet<u32>,
    inbuf: Vec<u8>,
    pub out: VecDeque<u8>,
    hash: String,
}

impl FakeNvr {
    pub fn new(hash: &str) -> Self {
        let mut rec = BTreeSet::new();
        // 12:00:00〜09、12:00:40〜44 (同じ時間の中の途切れ)、14:00:00〜02 (13 時は丸ごと無い)
        rec.extend((0..10).map(|s| t(12, 0, s)));
        rec.extend((40..45).map(|s| t(12, 0, s)));
        rec.extend((0..3).map(|s| t(14, 0, s)));
        FakeNvr { rec, inbuf: Vec::new(), out: VecDeque::new(), hash: hash.into() }
    }

    fn on_frame(&mut self, raw: &[u8]) {
        let typ = u16::from_le_bytes([raw[2], raw[3]]);
        let reply: Vec<Vec<u8>> = match typ {
            // hello
            0x4b0a | 0x000a => vec![proto::frame(0x14, b"\0\0RAY_DR_2208P\0")],
            0x01 => {
                let ok = &raw[8 + 16..] == self.hash.as_bytes();
                let code: u32 = if ok { 0xffff_ffff } else { 1 };
                vec![proto::frame(0x03, &code.to_le_bytes())]
            }
            0xb3 => vec![msg(0x99, &[v32(1, 0)])], // 関係ない応答は読み飛ばされる
            0xaf => self.rec_table(raw),
            0xab => self.frames(raw),
            other => panic!("知らない要求 0x{other:x}"),
        };
        for r in reply {
            self.out.extend(r);
        }
    }

    fn rec_table(&self, raw: &[u8]) -> Vec<Vec<u8>> {
        let tr = Template::from_raw(raw).unwrap().tree;
        let id = tlv::get_u32(&tr, &[1, 2]).unwrap();
        let g = tlv::get_u32(&tr, &[1, 3]).unwrap();
        let st = tlv::get_u32(&tr, &[1, 6, 2, 1]).unwrap();
        let mut out = Vec::new();
        let table = |time: u32, bitmap: Vec<u8>| {
            msg(0xb0, &[v32(1, id), c(2, vec![c(3, vec![c(2, vec![v32(1, time)])]), c(4, vec![vb(2, &bitmap)])])])
        };
        if g == 1 {
            // 日: 25 行 (時) × 9 列
            if proto::day_start(st) == proto::day_start(t(0, 0, 0)) {
                let mut bm = vec![0u8; 25 * 9];
                for &s in &self.rec {
                    bm[proto::hour_of(s) * 9] = 1;
                }
                out.push(table(proto::day_start(st), bm));
            }
        } else {
            // 月: 33 行 (日) × 9 列。最古から (start なし) でも 2026-12 だけ
            let mut bm = vec![0u8; 33 * 9];
            bm[10 * 9] = 1;
            bm[10 * 9 + 2] = 1;
            out.push(table(proto::month_start(t(0, 0, 0)), bm));
        }
        out.push(msg(0xb1, &[v32(1, id), v32(2, 2)]));
        out
    }

    fn frames(&self, raw: &[u8]) -> Vec<Vec<u8>> {
        let tr = Template::from_raw(raw).unwrap().tree;
        let id = tlv::get_u32(&tr, &[1, 3]).unwrap();
        assert_eq!(tlv::get_u32(&tr, &[1, 5]), Some(0), "カメラ 0 だけ");
        let ct = tlv::get_u32(&tr, &[1, 6, 2, 1]).unwrap();
        let ms = tlv::get_u32(&tr, &[1, 6, 3]).unwrap();
        let mut out = Vec::new();
        // カーソル以降の録画を 2 秒分まで (録画のある秒が 2 秒先に無ければ何も返らない = 途切れ)
        let start = proto::to_secs(ct);
        for &s in self.rec.range(ct..) {
            let sec = proto::to_secs(s);
            let f_ms = (sec - proto::to_secs(t(0, 0, 0))) as u32 * 1000;
            if sec >= start + 2 {
                break;
            }
            if f_ms < ms {
                continue;
            }
            let key = sec % 5 == 0 || s == t(12, 0, 40) || s == t(14, 0, 0);
            let mut blob = b"IDISHDR\x01\x02".to_vec();
            if key {
                blob.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0, 0x1e, 0xab, 0xcd, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80]);
                blob.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x80, 0x40]);
            } else {
                blob.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a, 0x02]);
            }
            let tree = [
                v32(1, id),
                c(
                    4,
                    vec![c(
                        2,
                        vec![
                            c(1, vec![v32(1, 1), c(2, vec![v32(1, s)]), v32(3, f_ms)]),
                            v32(2, s),
                            vb(11, &1920u32.to_le_bytes()[..2]),
                            vb(12, &1080u32.to_le_bytes()[..2]),
                            c(13, vec![vb(2, "構内１".as_bytes())]),
                            c(14, vec![vb(2, &blob)]),
                        ],
                    )],
                ),
            ];
            out.push(msg(0xac, &tree));
        }
        out.push(msg(0xad, &[v32(1, id)]));
        out
    }
}

impl Write for FakeNvr {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.inbuf.extend_from_slice(b);
        loop {
            if self.inbuf.len() < 8 {
                break;
            }
            // hello はキャプチャのままの 80 バイト (先頭が "(6" ではない)
            let n = if self.inbuf[..2] == proto::MAGIC {
                8 + u32::from_le_bytes(self.inbuf[4..8].try_into().unwrap()) as usize
            } else {
                80
            };
            if self.inbuf.len() < n {
                break;
            }
            let raw: Vec<u8> = self.inbuf.drain(..n).collect();
            if raw[..2] == proto::MAGIC {
                self.on_frame(&raw);
            } else {
                self.on_frame(&[0, 0, 0x0a, 0, 0, 0, 0, 0]);
            }
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for FakeNvr {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.out.is_empty() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "応答なし"));
        }
        let n = buf.len().min(self.out.len());
        for (i, b) in self.out.drain(..n).enumerate() {
            buf[i] = b;
        }
        Ok(n)
    }
}

