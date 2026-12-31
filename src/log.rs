//! The log file.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::dirs;

/// The size past which the log is moved aside.
const LIMIT: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Log {
    /// None: nothing is kept.
    file: Option<PathBuf>,
    /// Held while a line is written, so that one thread moves the file aside.
    writing: Arc<Mutex<()>>,
}

impl Log {
    /// The log `mcyenc.log` in `dir`.
    pub fn open(dir: &Path) -> io::Result<Log> {
        dirs::create_private(dir)?;
        let path = dir.join("mcyenc.log");
        dirs::open_private_append(&path)?;
        Ok(Log {
            file: Some(path),
            writing: Arc::default(),
        })
    }

    pub fn discard() -> Log {
        Log {
            file: None,
            writing: Arc::default(),
        }
    }

    /// The file, when there is one.
    pub fn path(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// Appends one line. A line that cannot be written is lost: logging never
    /// fails the caller.
    pub fn line(&self, text: &str) {
        let Some(path) = &self.file else {
            return;
        };
        // Held whether or not another thread panicked while it had it.
        let _writing = self.writing.lock();
        if fs::metadata(path).is_ok_and(|found| found.len() > LIMIT) {
            let _ = fs::rename(path, path.with_extension("log.1"));
        }
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let line = format!("{} {}\n", utc(seconds), text.replace(char::is_control, " "));
        let _ = dirs::open_private_append(path).and_then(|mut out| out.write_all(line.as_bytes()));
    }
}

/// Seconds since the epoch as `2026-12-29T10:11:12Z`.
fn utc(seconds: u64) -> String {
    let (days, of_day) = (seconds / 86_400, seconds % 86_400);
    // Days to a date, counting years from 1 March so that the leap day is the
    // last day of a year. An era is the 400 years after which it repeats.
    let from_march = days + 719_468;
    let era = from_march / 146_097;
    let of_era = from_march % 146_097;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let march_month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * march_month + 2) / 5 + 1;
    let month = (march_month + 2) % 12 + 1;
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// The text after a timestamp of the form `2026-12-29T10:11:12Z `.
    fn after_stamp(line: &str) -> &str {
        let (stamp, text) = line.split_once(' ').unwrap();
        let shape: String = stamp
            .chars()
            .map(|c| if c.is_ascii_digit() { '0' } else { c })
            .collect();
        assert_eq!(shape, "0000-00-00T00:00:00Z");
        text
    }

    #[test]
    fn timestamps() {
        for (seconds, expected) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (951_868_800, "2000-03-01T00:00:00Z"),
            (1_798_539_072, "2026-12-29T10:11:12Z"),
            (4_107_542_399, "2100-02-28T23:59:59Z"),
            (4_107_542_400, "2100-03-01T00:00:00Z"),
        ] {
            assert_eq!(utc(seconds), expected);
        }
    }

    #[test]
    fn appends_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        let log = Log::open(&dir).unwrap();
        assert_eq!(log.path(), Some(&*dir.join("mcyenc.log")));
        log.line("started a b");
        log.clone().line("refused: 441\r\nno");
        Log::open(&dir).unwrap().line("done");
        let text = read(&dir.join("mcyenc.log"));
        let lines: Vec<&str> = text.lines().map(after_stamp).collect();
        assert_eq!(lines, ["started a b", "refused: 441  no", "done"]);
    }

    #[test]
    fn shared_between_threads() {
        fn shared<T: Clone + Send + Sync>() {}
        shared::<Log>();
    }

    #[test]
    fn discard_writes_nothing() {
        let log = Log::discard();
        log.line("x");
        // It has no file to write to.
        assert_eq!(log.path(), None);
    }

    #[test]
    fn rotates_past_five_mib() {
        let tmp = tempfile::tempdir().unwrap();
        let log = Log::open(tmp.path()).unwrap();
        let file = tmp.path().join("mcyenc.log");
        let old = tmp.path().join("mcyenc.log.1");
        let fill = |size| std::fs::File::create(&file).unwrap().set_len(size).unwrap();

        fill(5 * 1024 * 1024);
        log.line("kept");
        assert!(!old.exists());

        log.line("after");
        assert!(std::fs::metadata(&old).unwrap().len() > 5 * 1024 * 1024);
        assert_eq!(after_stamp(read(&file).trim_end()), "after");

        // The one before is replaced.
        fill(5 * 1024 * 1024 + 1);
        log.line("again");
        assert_eq!(std::fs::metadata(&old).unwrap().len(), 5 * 1024 * 1024 + 1);
    }

    #[test]
    fn a_vanished_folder_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        let log = Log::open(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        log.line("x");
        assert!(!dir.exists());
    }

    #[test]
    fn open_fails() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f"), "").unwrap();
        assert!(Log::open(&tmp.path().join("f")).is_err());
        std::fs::create_dir(tmp.path().join("mcyenc.log")).unwrap();
        assert!(Log::open(tmp.path()).is_err());
    }
}
