//! 偽の NVR を相手に、ログイン・録画一覧・途切れの飛ばし・MP4 の書き出しを通す。

mod fake;

use std::io::Cursor;

use cam_idis::fetch::{self, CANCELLED};
use cam_idis::proto;
use cam_idis::session::{password_hash, Session};
use fake::{t, FakeNvr};

fn login() -> Session<FakeNvr> {
    let hash = password_hash("secret");
    let mut s = Session::open(FakeNvr::new(&hash), false).unwrap();
    assert!(s.server_info.iter().any(|x| x.contains("RAY_DR_2208P")));
    s.login_ok("admin", &hash.to_ascii_lowercase()).unwrap();
    s
}

#[test]
fn wrong_password_is_refused() {
    let mut s = Session::open(FakeNvr::new(&password_hash("secret")), false).unwrap();
    let e = s.login_ok("admin", &password_hash("nope")).unwrap_err();
    assert!(e.to_string().contains("ログインできません"), "{e}");
}

#[test]
fn lists_days_and_hours() {
    let mut s = login();
    let days = fetch::list_days(&mut s).unwrap();
    assert_eq!(days, vec![fetch::DayRec { day: t(0, 0, 0), cams: vec![0, 2] }]);

    let hours = fetch::list_day(&mut s, t(9, 30, 0)).unwrap().unwrap();
    assert_eq!(hours.len(), 24);
    let with: Vec<usize> = (0..24).filter(|&h| !hours[h].is_empty()).collect();
    assert_eq!(with, vec![12, 14]);
    assert_eq!(fetch::list_day(&mut s, proto::pack_time(2026, 12, 11, 0, 0, 0)).unwrap(), None);
}

#[test]
fn fetches_across_gaps_into_mp4() {
    let mut s = login();
    let mut seen = Vec::new();
    let (sum, out) = fetch::fetch(&mut s, 0, t(11, 59, 0), t(14, 30, 0), Cursor::new(Vec::new()), &mut |p| {
        seen.push(p.clone());
        true
    })
    .unwrap();
    // 録画の無い 11:59 から始めても、時単位の一覧で 12:00 へ寄せる。13 時は飛ばす
    assert_eq!(sum.frames, 18);
    assert_eq!(sum.first, t(12, 0, 0));
    assert_eq!(sum.last, t(14, 0, 2));
    assert_eq!(sum.gaps, 2);
    assert_eq!(sum.size, (1920, 1080));
    assert_eq!(sum.name.as_deref(), Some("構内１"));
    assert!(seen.windows(2).all(|w| w[0].frames <= w[1].frames));

    let bytes = out.into_inner();
    let size = bytes.len() as u64;
    let r = mp4::Mp4Reader::read_header(Cursor::new(bytes), size).unwrap();
    let tr = r.tracks().values().next().unwrap();
    assert_eq!(tr.sample_count(), 18);
    assert_eq!(tr.width(), 1920);
}

#[test]
fn progress_false_cancels() {
    let mut s = login();
    let e = fetch::fetch(&mut s, 0, t(12, 0, 0), t(12, 1, 0), Cursor::new(Vec::new()), &mut |_| false).unwrap_err();
    assert_eq!(e, CANCELLED);
}

#[test]
fn no_recording_in_range() {
    let mut s = login();
    let e = fetch::fetch(&mut s, 0, t(15, 0, 0), t(16, 0, 0), Cursor::new(Vec::new()), &mut |_| true).unwrap_err();
    assert!(e.contains("録画がありません"), "{e}");
    let e = fetch::fetch(&mut s, 9, t(12, 0, 0), t(12, 1, 0), Cursor::new(Vec::new()), &mut |_| true).unwrap_err();
    assert!(e.contains("カメラは"), "{e}");
}
