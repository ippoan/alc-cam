//! 旧アルコール検知機の測定の記録 (`<dir>/tdata/YYYYMMDD.dat` と `<dir>/tdata_old/YYYYMMDD.dat`) を読む (0.5.18〜)。
//!
//! - 読むだけ。書かない・消さない。std の `File::open` は Windows で読み・書き・削除を他へ許したまま開くので、検知機の書き込みを妨げない
//! - 見るのはこの PC の今日を含む 7 日分の決まった名前だけ (フォルダの一覧は取らない)。リンクはたどらない
//! - 中身は解かずに base64 で返す (Shift_JIS の表を読むのは見る側の画面)。氏名が入るので、中身もフォルダのパスもログ・文言に出さない
//!
//! Windows 7 の PC で使うので、Windows 7 向けの host にも入れる。

use std::fs;
use std::io::{self, Read};
use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine as _};

use crate::native::{LegacyAlcFile, LegacyAlcSkipped, Out};

const FOLDERS: [&str; 2] = ["tdata", "tdata_old"];
/// 今日を含む日数
const DAYS: usize = 7;
/// 1 本の上限。7 日 × 2 フォルダが全部この大きさでも、base64 で約 600KB = Chrome が host から受ける 1 通の上限 (1MB) に収まる
const MAX_BYTES: u64 = 32 * 1024;

type Date = (u16, u16, u16);

/// `legacy_alc_read` の答え
pub fn answer(id: String, dir: &str) -> Out {
    match read(Path::new(dir), today()) {
        Ok((files, skipped)) => Out::LegacyAlcFiles { id, files, skipped },
        Err(message) => Out::LegacyAlcError { id, message },
    }
}

fn read(dir: &Path, today: Date) -> Result<(Vec<LegacyAlcFile>, Vec<LegacyAlcSkipped>), String> {
    if !dir.is_absolute() {
        return Err("フォルダはドライブ名から始まる形で指定してください".into());
    }
    let dates: Vec<String> = std::iter::successors(Some(today), |d| Some(previous_day(*d)))
        .take(DAYS)
        .map(|(y, m, d)| format!("{y:04}{m:02}{d:02}"))
        .collect();
    let (mut files, mut skipped) = (Vec::new(), Vec::new());
    let mut found = false;
    for folder in FOLDERS {
        let path = dir.join(folder);
        // symlink_metadata なので、リンク (ジャンクションも) は is_dir にならない
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        found = true;
        for date in &dates {
            match read_file(&path.join(format!("{date}.dat"))) {
                Ok(None) => {}
                Ok(Some(body)) => files.push(LegacyAlcFile { folder, date: date.clone(), data: STANDARD.encode(body) }),
                Err(reason) => skipped.push(LegacyAlcSkipped { folder, date: date.clone(), reason }),
            }
        }
    }
    if !found {
        return Err("指定のフォルダに tdata も tdata_old もありません".into());
    }
    Ok((files, skipped))
}

/// 1 本読む。無ければ `None`、読まなかったら理由
fn read_file(path: &Path) -> Result<Option<Vec<u8>>, String> {
    // io::Error の文言でなく種類だけを出す (パスを混ぜない)
    let unreadable = |e: io::Error| format!("読めません ({:?})", e.kind());
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unreadable(e)),
    };
    if !meta.is_file() {
        return Err("普通のファイルではありません".into());
    }
    let mut body = Vec::new();
    if meta.len() <= MAX_BYTES {
        // 大きさを見てから読むまでに増えても、上限 + 1 バイトで止まる
        fs::File::open(path).and_then(|f| f.take(MAX_BYTES + 1).read_to_end(&mut body)).map_err(unreadable)?;
    }
    if meta.len().max(body.len() as u64) > MAX_BYTES {
        return Err("32KB を超えています".into());
    }
    Ok(Some(body))
}

fn previous_day((y, m, d): Date) -> Date {
    if d > 1 {
        return (y, m, d - 1);
    }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    match m {
        1 => (y - 1, 12, 31),
        3 => (y, 2, if leap { 29 } else { 28 }),
        5 | 7 | 10 | 12 => (y, m - 1, 30),
        _ => (y, m - 1, 31),
    }
}

/// この PC の今日 (検知機もこの PC の時計でファイル名を付ける)
#[cfg(windows)]
fn today() -> Date {
    use windows_sys::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetLocalTime};
    // SAFETY: SYSTEMTIME は整数だけの構造体で、GetLocalTime は渡した 1 つを埋めるだけ
    let t = unsafe {
        let mut t: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    (t.wYear, t.wMonth, t.wDay)
}

/// Windows 以外 (開発・テスト) は JST
#[cfg(not(windows))]
fn today() -> Date {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let ymd: u32 = cam_sd::jst_date_hour(ms).0.parse().unwrap_or(19_700_101);
    ((ymd / 10_000) as u16, (ymd / 100 % 100) as u16, (ymd % 100) as u16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// テスト 1 本ごとのフォルダ (終わったら消す)
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let p = std::env::temp_dir().join(format!("alc-cam-legacy-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Dir(p)
        }

        fn put(&self, path: &str, body: &[u8]) {
            let p = self.0.join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const TODAY: Date = (2026, 3, 3);

    fn names(files: &[LegacyAlcFile]) -> Vec<(&str, &str)> {
        files.iter().map(|f| (f.folder, f.date.as_str())).collect()
    }

    #[test]
    fn reads_seven_days_including_today() {
        let d = Dir::new("days");
        // 2/24 = 8 日前まで遡らない。3/4 = 未来
        for date in ["20260224", "20260225", "20260228", "20260303", "20260304"] {
            d.put(&format!("tdata/{date}.dat"), b"x");
        }
        let (files, skipped) = read(&d.0, TODAY).unwrap();
        assert_eq!(names(&files), [("tdata", "20260303"), ("tdata", "20260228"), ("tdata", "20260225")]);
        assert!(skipped.is_empty());
    }

    #[test]
    fn reads_both_folders_as_raw_bytes() {
        let d = Dir::new("both");
        // Shift_JIS の「試験」。UTF-8 としては読めないバイトもそのまま返る
        let body = b"0001,\x8e\x8e\x8c\xb1,0.000\r\n";
        d.put("tdata/20260303.dat", body);
        d.put("tdata_old/20260303.dat", b"old");
        let (files, _) = read(&d.0, TODAY).unwrap();
        assert_eq!(names(&files), [("tdata", "20260303"), ("tdata_old", "20260303")]);
        assert_eq!(STANDARD.decode(&files[0].data).unwrap(), body);
        assert_eq!(STANDARD.decode(&files[1].data).unwrap(), b"old");
    }

    #[test]
    fn skips_files_over_the_limit() {
        let d = Dir::new("large");
        d.put("tdata/20260303.dat", &vec![b'a'; MAX_BYTES as usize + 1]);
        d.put("tdata/20260302.dat", &vec![b'a'; MAX_BYTES as usize]);
        let (files, skipped) = read(&d.0, TODAY).unwrap();
        assert_eq!(names(&files), [("tdata", "20260302")]);
        assert_eq!((skipped.len(), skipped[0].folder, skipped[0].date.as_str()), (1, "tdata", "20260303"));
        assert!(skipped[0].reason.contains("32KB"));
    }

    #[test]
    fn one_folder_is_enough_but_none_is_an_error() {
        let d = Dir::new("missing");
        assert!(read(&d.0, TODAY).is_err());
        assert!(read(&d.0.join("nothing"), TODAY).is_err());
        assert!(read(Path::new("tdata"), TODAY).is_err(), "相対パスは受けない");
        fs::create_dir(d.0.join("tdata_old")).unwrap();
        assert_eq!(read(&d.0, TODAY).unwrap(), (vec![], vec![]));
    }

    #[test]
    fn ignores_other_names() {
        let d = Dir::new("names");
        for name in ["20260303.txt", "20260303.dat.bak", "a20260303.dat", "2026033.dat", "sub/20260303.dat"] {
            d.put(&format!("tdata/{name}"), b"x");
        }
        d.put("20260303.dat", b"x");
        d.put("other/20260303.dat", b"x");
        assert_eq!(read(&d.0, TODAY).unwrap(), (vec![], vec![]));
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_links() {
        let out = Dir::new("outside");
        out.put("20260303.dat", b"secret");
        let d = Dir::new("links");
        fs::create_dir(d.0.join("tdata")).unwrap();
        std::os::unix::fs::symlink(out.0.join("20260303.dat"), d.0.join("tdata/20260303.dat")).unwrap();
        std::os::unix::fs::symlink(&out.0, d.0.join("tdata_old")).unwrap();
        let (files, skipped) = read(&d.0, TODAY).unwrap();
        assert!(files.is_empty());
        assert_eq!((skipped.len(), skipped[0].folder), (1, "tdata"));
    }

    #[test]
    fn previous_day_crosses_months() {
        for (day, before) in [
            ((2026, 3, 3), (2026, 3, 2)),
            ((2026, 3, 1), (2026, 2, 28)),
            ((2028, 3, 1), (2028, 2, 29)),
            ((2100, 3, 1), (2100, 2, 28)),
            ((2026, 1, 1), (2025, 12, 31)),
            ((2026, 5, 1), (2026, 4, 30)),
            ((2026, 8, 1), (2026, 7, 31)),
            ((2026, 12, 1), (2026, 11, 30)),
        ] {
            assert_eq!(previous_day(day), before);
        }
    }

    #[test]
    fn answer_carries_the_id_and_hides_the_path() {
        let d = Dir::new("answer");
        let dir = d.0.to_str().unwrap();
        let Out::LegacyAlcError { id, message } = answer("q1".into(), dir) else { panic!("フォルダが無い") };
        assert_eq!(id, "q1");
        assert!(!message.contains(dir));
        fs::create_dir(d.0.join("tdata")).unwrap();
        assert_eq!(answer("q2".into(), dir), Out::LegacyAlcFiles { id: "q2".into(), files: vec![], skipped: vec![] });
    }
}
