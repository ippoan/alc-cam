//! Windows 7 向けの 32 ビット host (`i686-win7-windows-msvc`) の `idis`: IDIS の NVR の録画は入れない
//! (`cam-idis` を依存に持たない)。idis_* の要求には「使えません」を返す (拡張が答えを待ち続けないため)。

use std::sync::mpsc::{self, Receiver, Sender};

use crate::native::{IdisNvr, Out};

const UNSUPPORTED: &str = "この PC の host (Windows 7 向け) では IDIS の録画の取り出しは使えません";

// 中身は読まない (形を idis.rs と揃えるだけ)
#[allow(dead_code)]
pub enum Job {
    List { id: String },
    ListDay { id: String, date: String },
    Fetch { id: String, cam: u32, from: String, to: String },
}

pub struct Idis {
    tx: Sender<Out>,
    pub rx: Receiver<Out>,
}

impl Idis {
    pub fn start() -> Idis {
        let (tx, rx) = mpsc::channel();
        Idis { tx, rx }
    }

    pub fn send(&self, job: Job, _nvr: Option<IdisNvr>, _names: Vec<String>) {
        let (Job::List { id } | Job::ListDay { id, .. } | Job::Fetch { id, .. }) = job;
        let _ = self.tx.send(Out::IdisError { id, message: UNSUPPORTED.into() });
    }

    pub fn cancel(&self, _id: &str) {}

    pub fn is_busy(&self) -> bool {
        false
    }
}

/// `idis-*` のコマンドも使えない
pub fn cli(args: &[String]) -> Option<i32> {
    args.get(1).filter(|c| c.starts_with("idis-")).map(|_| {
        eprintln!("{UNSUPPORTED}");
        1
    })
}
