//! 偽の NVR を TCP で立てる (実機なしで host と拡張の画面を通すため)。パスワードは `secret`。
//!
//!   cargo run -p cam-idis --example fake_nvr -- 127.0.0.1:18016
//!   IDIS_NVR=127.0.0.1:18016 IDIS_PASSWORD=secret alc-cam-host idis-list

#[path = "../tests/fake/mod.rs"]
mod fake;

use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::thread;

fn main() {
    let addr = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:18016".into());
    let l = TcpListener::bind(&addr).expect("bind");
    eprintln!("偽の NVR: {addr} (パスワード secret)");
    for s in l.incoming().flatten() {
        thread::spawn(move || {
            let mut s = s;
            let mut nvr = fake::FakeNvr::new(&cam_idis::session::password_hash("secret"));
            let mut buf = [0u8; 4096];
            loop {
                let n = match s.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                nvr.write_all(&buf[..n]).expect("fake");
                let out: Vec<u8> = nvr.out.drain(..).collect();
                if let Err(e) = s.write_all(&out) {
                    if e.kind() != ErrorKind::Interrupted {
                        return;
                    }
                }
            }
        });
    }
}
