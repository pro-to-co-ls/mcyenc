//! What was uploaded and what is in progress.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::config::plain;
use crate::dirs;
use crate::log::Log;
use crate::names;
use crate::types::PostFile;

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    /// The parser's own error is not kept: it quotes values.
    #[error("{}: {message}", path.display())]
    Json { path: PathBuf, message: String },
    /// Another program has the state folder.
    #[error("mcyenc is already running")]
    Running,
}

/// Names the file an error is about.
trait At<T> {
    fn at(self, path: &Path) -> Result<T, StateError>;
}

impl<T> At<T> for io::Result<T> {
    fn at(self, path: &Path) -> Result<T, StateError> {
        self.map_err(|source| StateError::Io {
            path: path.to_path_buf(),
            source,
        })
    }
}

impl<T> At<T> for serde_json::Result<T> {
    fn at(self, path: &Path) -> Result<T, StateError> {
        self.map_err(|error| StateError::Json {
            path: path.to_path_buf(),
            message: json_message(&error),
        })
    }
}

/// The line and what is wrong with it. Writing has no line.
fn json_message(error: &serde_json::Error) -> String {
    match error.line() {
        0 => json_reason(error),
        line => format!("line {line}: {}", json_reason(error)),
    }
}

/// What is wrong, without the line.
fn json_reason(error: &serde_json::Error) -> String {
    let text = error.to_string();
    let message = text.rsplit_once(" at line ").map(|(message, _)| message);
    plain(message.unwrap_or(&text))
}

/// Cuts off what follows the first `whole` bytes of a file. The handle that
/// appends cannot do that on every system.
fn cut_off(path: &Path, whole: usize) -> Result<(), StateError> {
    let file = OpenOptions::new().write(true).open(path);
    file.and_then(|file| file.set_len(whole as u64)).at(path)
}

/// One line of `done.jsonl`.
#[derive(Serialize, Deserialize)]
struct Done {
    path: PathBuf,
    hash: String,
    time: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Packing,
    Posting,
}

/// A post in progress.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub source: PathBuf,
    pub name: String,
    pub paths: Vec<PathBuf>,
    pub hash: String,
    /// Holds the files of the post, whatever the settings say by now. An
    /// absolute path that ends in the hash.
    pub folder: PathBuf,
    pub password: String,
    pub poster: String,
    #[serde(with = "hex")]
    pub secret: [u8; 32],
    pub groups: Vec<String>,
    pub article_size: u64,
    pub volume_size: u64,
    pub recovery_percent: u8,
    pub phase: Phase,
    /// Empty while packing. Then the volumes of the archive, one at least, and
    /// the recovery files. Each name starts with the hash.
    #[serde(with = "files")]
    pub files: Vec<PostFile>,
    pub created: u64,
}

impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record")
            .field("source", &self.source)
            .field("name", &self.name)
            .field("paths", &self.paths)
            .field("hash", &self.hash)
            .field("folder", &self.folder)
            .field("password", &"***")
            .field("poster", &self.poster)
            .field("secret", &"***")
            .field("groups", &self.groups)
            .field("article_size", &self.article_size)
            .field("volume_size", &self.volume_size)
            .field("recovery_percent", &self.recovery_percent)
            .field("phase", &self.phase)
            .field("files", &self.files)
            .field("created", &self.created)
            .finish()
    }
}

impl Record {
    /// Reads a record. Folders are deleted and files posted by what it says,
    /// and it is a file that anything may have written.
    fn read(path: &Path) -> Result<Record, StateError> {
        let text = fs::read(path).at(path)?;
        let record: Record = serde_json::from_slice(&text).at(path)?;
        let hash = record.hash.as_str();
        let folder = &record.folder;
        // The rest of a name that starts with the hash. Without a separator it
        // is the name of a file right in the folder.
        let is_name = |rest: &str| !rest.contains(['/', '\\']);
        let is_own = |file: &PostFile| file.name.strip_prefix(hash).is_some_and(is_name);
        // The volumes come first.
        let first = record.files.first();
        let has_volume = first.is_some_and(|file| !names::is_recovery(&file.name));
        let checks = [
            (
                is_hash(hash) && path.file_stem() == Some(hash.as_ref()),
                "wrong hash",
            ),
            (
                folder.is_absolute() && folder.file_name() == Some(hash.as_ref()),
                "wrong folder",
            ),
            (record.files.iter().all(is_own), "wrong file name"),
            (record.article_size > 0, "wrong article_size"),
            (record.volume_size > 0, "wrong volume_size"),
            (
                record.phase == Phase::Packing || has_volume,
                "no archive volume",
            ),
        ];
        match checks.iter().find(|(is_right, _)| !is_right) {
            Some((_, message)) => Err(StateError::Json {
                path: path.to_path_buf(),
                message: message.to_string(),
            }),
            None => Ok(record),
        }
    }
}

fn is_hash(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

mod hex {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(secret: &[u8; 32], serializer: S) -> Result<S::Ok, S::Error> {
        let text: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
        serializer.serialize_str(&text)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u8; 32], D::Error> {
        let text = String::deserialize(deserializer)?;
        let digits: Option<Vec<u32>> = text.chars().map(|c| c.to_digit(16)).collect();
        let bytes: Option<Vec<u8>> = digits.map(|digits| {
            digits
                .chunks(2)
                .map(|pair| pair.iter().fold(0, |byte, &digit| byte * 16 + digit as u8))
                .collect()
        });
        bytes
            .filter(|_| text.len() == 64)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| D::Error::custom("secret is not 64 hex digits"))
    }
}

mod files {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::types::PostFile;

    #[derive(Serialize, Deserialize)]
    struct Entry {
        name: String,
        size: u64,
    }

    pub fn serialize<S: Serializer>(files: &[PostFile], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(files.iter().map(|file| Entry {
            name: file.name.clone(),
            size: file.size,
        }))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<PostFile>, D::Error> {
        let entries = Vec::<Entry>::deserialize(deserializer)?;
        Ok(entries
            .into_iter()
            .map(|Entry { name, size }| PostFile { name, size })
            .collect())
    }
}

/// The folders in `done.jsonl`. Every line of it is whole after this, so that
/// the next one starts a line. A line that cannot be read is an error: its
/// folder would be uploaded again.
fn read_done(path: &Path) -> Result<HashSet<PathBuf>, StateError> {
    let mut file = dirs::open_private_append(path).at(path)?;
    let mut text = Vec::new();
    file.read_to_end(&mut text).at(path)?;
    let mut done = HashSet::new();
    for (number, line) in (1..).zip(text.split_inclusive(|&byte| byte == b'\n')) {
        let is_ended = line.ends_with(b"\n");
        match serde_json::from_slice::<Done>(line) {
            Ok(entry) => {
                done.insert(entry.path);
                // An editor may have left it out.
                if !is_ended {
                    file.write_all(b"\n").at(path)?;
                }
            }
            // The program was killed while it wrote this one.
            Err(error) if !is_ended && error.is_eof() => cut_off(path, text.len() - line.len())?,
            Err(_) if line.trim_ascii().is_empty() => {}
            Err(error) => {
                return Err(StateError::Json {
                    path: path.to_path_buf(),
                    message: format!("line {number}: {}", json_reason(&error)),
                });
            }
        }
    }
    Ok(done)
}

/// The state folder. One program at a time has it, where the disk has locks.
#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
    lock: File,
    done: Arc<HashSet<PathBuf>>,
}

impl Store {
    /// `log` gets a line when the folder is on a disk without locks.
    pub fn open(dir: &Path, log: &Log) -> Result<Store, StateError> {
        Store::open_with(dir, log, File::try_lock)
    }

    /// `try_lock` locks a file for this program.
    fn open_with(
        dir: &Path,
        log: &Log,
        try_lock: fn(&File) -> Result<(), TryLockError>,
    ) -> Result<Store, StateError> {
        let posts = dir.join("posts");
        dirs::create_private(&posts).at(&posts)?;
        // Before anything is read: the other program is writing it.
        let path = dir.join("lock");
        let lock = dirs::open_private_append(&path).at(&path)?;
        match try_lock(&lock) {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(StateError::Running),
            // Some shares have no locks. That is no reason never to run there.
            Err(TryLockError::Error(error)) => {
                log.line(&format!("no lock on {}: {error}", dir.display()));
            }
        }
        let done = read_done(&dir.join("done.jsonl"))?;
        Ok(Store {
            dir: dir.to_path_buf(),
            lock,
            done: Arc::new(done),
        })
    }

    pub fn is_done(&self, path: &Path) -> bool {
        self.done.contains(path)
    }

    /// The folders done until now.
    pub fn done(&self) -> Arc<HashSet<PathBuf>> {
        self.done.clone()
    }

    pub fn mark_done(&mut self, path: &Path, hash: &str, time: u64) -> Result<(), StateError> {
        let file = self.dir.join("done.jsonl");
        let mut line = serde_json::to_string(&Done {
            path: path.to_path_buf(),
            hash: hash.to_string(),
            time,
        })
        .at(&file)?;
        line.push('\n');
        dirs::open_private_append(&file)
            .and_then(|mut out| {
                out.write_all(line.as_bytes())?;
                out.sync_data()
            })
            .at(&file)?;
        Arc::make_mut(&mut self.done).insert(path.to_path_buf());
        Ok(())
    }

    fn post_file(&self, hash: &str, extension: &str) -> PathBuf {
        self.dir.join("posts").join(format!("{hash}.{extension}"))
    }

    /// The records, oldest first.
    pub fn in_progress(&self) -> Result<Vec<Record>, StateError> {
        let posts = self.dir.join("posts");
        let mut records = Vec::new();
        for entry in fs::read_dir(&posts).at(&posts)? {
            let path = entry.at(&posts)?.path();
            if path.extension().is_some_and(|found| found == "json") {
                records.push(Record::read(&path)?);
            }
        }
        records.sort_by(|a, b| (a.created, &a.hash).cmp(&(b.created, &b.hash)));
        Ok(records)
    }

    /// Whether there is a record of this post.
    pub fn is_in_progress(&self, hash: &str) -> bool {
        self.post_file(hash, "json").exists()
    }

    pub fn save(&self, record: &Record) -> Result<(), StateError> {
        let path = self.post_file(&record.hash, "json");
        let text = serde_json::to_vec(record).at(&path)?;
        dirs::write_private(&path, &text).at(&path)
    }

    /// Removes the record, then the journal. A file that is not there is fine.
    pub fn remove(&self, hash: &str) -> Result<(), StateError> {
        for extension in ["json", "journal"] {
            let path = self.post_file(hash, extension);
            match fs::remove_file(&path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(error).at(&path);
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn journal(&self, hash: &str) -> Result<Journal, StateError> {
        Journal::open(self.post_file(hash, "journal"))
    }
}

impl Drop for Store {
    /// Closing the file is not enough while a program that is just being
    /// started has a copy of it.
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

/// Which message IDs of a post are settled.
#[derive(Debug)]
pub struct Journal {
    path: PathBuf,
    file: File,
    /// File, part and attempt that have a line.
    settled: HashSet<(u32, u32, u32)>,
    /// The attempt the server has of a file's part, and its size.
    ok: HashMap<(u32, u32), (u32, u64)>,
}

impl Journal {
    fn open(path: PathBuf) -> Result<Journal, StateError> {
        let mut file = dirs::open_private_append(&path).at(&path)?;
        let mut text = Vec::new();
        file.read_to_end(&mut text).at(&path)?;
        // A torn line could read as a shorter size.
        let whole = text
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |end| end + 1);
        if whole < text.len() {
            cut_off(&path, whole)?;
            text.truncate(whole);
        }
        let mut journal = Journal {
            path,
            file,
            settled: HashSet::new(),
            ok: HashMap::new(),
        };
        for line in String::from_utf8_lossy(&text).lines() {
            journal.read(line);
        }
        Ok(journal)
    }

    /// Takes one line. A line that cannot be read changes nothing.
    fn read(&mut self, line: &str) -> Option<()> {
        let mut words = line.split(' ');
        let kind = words.next()?;
        let file = words.next()?.parse().ok()?;
        let part = words.next()?.parse().ok()?;
        let attempt = words.next()?.parse().ok()?;
        let bytes = words.next().map(str::parse);
        match (kind, bytes) {
            ("ok", Some(Ok(bytes))) => self.apply(file, part, attempt, Some(bytes)),
            ("no", None) => self.apply(file, part, attempt, None),
            _ => return None,
        }
        Some(())
    }

    /// `bytes` for an ok, `None` for a no.
    fn apply(&mut self, file: u32, part: u32, attempt: u32, bytes: Option<u64>) {
        self.settled.insert((file, part, attempt));
        match bytes {
            Some(bytes) => {
                self.ok.insert((file, part), (attempt, bytes));
            }
            None => {
                if self.ok(file, part).is_some_and(|(had, _)| had == attempt) {
                    self.ok.remove(&(file, part));
                }
            }
        }
    }

    /// The lowest attempt without a line.
    pub fn attempt(&self, file: u32, part: u32) -> u32 {
        let mut attempt = 0;
        while self.settled.contains(&(file, part, attempt)) {
            attempt += 1;
        }
        attempt
    }

    /// The attempt and the size of the article the server has.
    pub fn ok(&self, file: u32, part: u32) -> Option<(u32, u64)> {
        self.ok.get(&(file, part)).copied()
    }

    pub fn record_ok(
        &mut self,
        file: u32,
        part: u32,
        attempt: u32,
        bytes: u64,
    ) -> Result<(), StateError> {
        self.write(&format!("ok {file} {part} {attempt} {bytes}\n"))?;
        self.apply(file, part, attempt, Some(bytes));
        Ok(())
    }

    /// Also takes back an ok of this attempt.
    pub fn record_no(&mut self, file: u32, part: u32, attempt: u32) -> Result<(), StateError> {
        self.write(&format!("no {file} {part} {attempt}\n"))?;
        self.apply(file, part, attempt, None);
        Ok(())
    }

    /// One write per line, so it is with the system once this returns.
    fn write(&mut self, line: &str) -> Result<(), StateError> {
        self.file.write_all(line.as_bytes()).at(&self.path)
    }

    /// Puts the lines on disk.
    pub fn sync(&mut self) -> Result<(), StateError> {
        self.file.sync_data().at(&self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "0123456789abcdef0123456789abcdef";
    const B: &str = "fedcba9876543210fedcba9876543210";

    fn record(hash: &str, created: u64) -> Record {
        let mut secret = [0u8; 32];
        for (i, byte) in secret.iter_mut().enumerate() {
            *byte = i as u8 * 8;
        }
        Record {
            source: "/m/Movie \"B\" ä".into(),
            name: "Movie \"B\" ä".into(),
            paths: vec!["/m/Movie \"B\" ä/a.mkv".into()],
            hash: hash.into(),
            folder: std::env::temp_dir().join(hash),
            password: "pw".into(),
            poster: "a <a@b.c>".into(),
            secret,
            groups: vec!["alt.binaries.misc".into()],
            article_size: 716_800,
            volume_size: 45_875_200,
            recovery_percent: 10,
            phase: Phase::Posting,
            files: vec![PostFile {
                name: format!("{hash}.7z"),
                size: 123,
            }],
            created,
        }
    }

    fn open(dir: &Path) -> Store {
        Store::open(dir, &Log::discard()).unwrap()
    }

    /// Why the state folder cannot be opened.
    fn refused(dir: &Path) -> String {
        let store = Store::open(dir, &Log::discard());
        store.map(drop).unwrap_err().to_string()
    }

    #[test]
    fn done_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        let mut store = open(&dir);
        assert!(!store.is_done(Path::new("/m/a")));
        let before = store.done();
        store.mark_done(Path::new("/m/a"), "h", 7).unwrap();
        assert!(store.is_done(Path::new("/m/a")));
        assert!(before.is_empty());
        assert!(store.done().contains(Path::new("/m/a")));
        assert_eq!(
            fs::read_to_string(dir.join("done.jsonl")).unwrap(),
            "{\"path\":\"/m/a\",\"hash\":\"h\",\"time\":7}\n"
        );
        drop(store);
        assert!(open(&dir).is_done(Path::new("/m/a")));
    }

    #[test]
    fn done_with_a_torn_last_line() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("done.jsonl");
        fs::write(
            &file,
            b"{\"path\":\"/a\",\"hash\":\"h\",\"time\":1}\n{\"path\":\"/b\xc3",
        )
        .unwrap();
        let mut store = open(tmp.path());
        assert!(store.is_done(Path::new("/a")));
        assert_eq!(store.done().len(), 1);
        store.mark_done(Path::new("/c"), "h", 2).unwrap();
        drop(store);
        let store = open(tmp.path());
        assert!(store.is_done(Path::new("/a")));
        assert!(store.is_done(Path::new("/c")));
        assert_eq!(store.done().len(), 2);
        // The torn line is gone: every line is whole.
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
    }

    /// Its folder would be uploaded again. Nothing but the last line is torn,
    /// and only where the file ends in the middle of it.
    #[test]
    fn done_with_a_line_that_does_not_parse() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("done.jsonl");
        let good = "{\"path\":\"/a\",\"hash\":\"h\",\"time\":1}\n";
        let bare = good.trim_end();
        let cut = "{\"path\":\"/secret";
        for (text, expected) in [
            (format!("{good}{cut}\n{good}"), "line 2: "),
            (format!("{good}\n{cut}\n"), "line 3: "),
            (format!("{good}{bare},"), "line 2: trailing characters"),
            (format!("/secret\n{good}"), "line 1: expected value"),
            (
                format!("{good}{{\"path\":\"/secret\"}}\n"),
                "line 2: missing field `hash`",
            ),
            (
                "{\"path\":\"/a\",\"hash\":\"h\",\"time\":\"secret\"}\n".to_owned(),
                "line 1: expected a number",
            ),
            // The mark some editors put at the start of a file.
            (format!("\u{feff}{good}{good}"), "line 1: expected value"),
            (format!("\u{feff}{bare}"), "line 1: expected value"),
        ] {
            fs::write(&file, &text).unwrap();
            let error = refused(tmp.path());
            let expected = format!("{}: {expected}", file.display());
            assert!(error.starts_with(&expected), "{text:?}: {error}");
            assert!(!error.contains("secret"), "{error}");
            assert_eq!(fs::read_to_string(&file).unwrap(), text);
        }
    }

    /// An editor may leave empty lines, and end lines as Windows does.
    #[test]
    fn done_with_lines_that_say_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let line = |path: &str| format!("{{\"path\":\"{path}\",\"hash\":\"h\",\"time\":1}}");
        let text = format!("\r\n{}\r\n\n  \n{}\n\n", line("/a"), line("/b"));
        fs::write(tmp.path().join("done.jsonl"), text).unwrap();
        assert_eq!(open(tmp.path()).done().len(), 2);
    }

    /// The file is edited by hand to make the program forget a folder, and an
    /// editor may leave the last line without its newline.
    #[test]
    fn done_without_a_final_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("done.jsonl");
        fs::write(&file, "{\"path\":\"/a\",\"hash\":\"h\",\"time\":1}").unwrap();
        let mut store = open(tmp.path());
        assert!(store.is_done(Path::new("/a")));
        store.mark_done(Path::new("/b"), "h", 2).unwrap();
        drop(store);
        assert_eq!(open(tmp.path()).done().len(), 2);
    }

    #[test]
    fn done_loads_many_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let lines: String = (0..100_000)
            .map(|i| format!("{{\"path\":\"/m/{i}\",\"hash\":\"h\",\"time\":1}}\n"))
            .collect();
        fs::write(tmp.path().join("done.jsonl"), lines).unwrap();
        let store = open(tmp.path());
        assert_eq!(store.done().len(), 100_000);
        assert!(store.is_done(Path::new("/m/99999")));
    }

    #[cfg(unix)]
    #[test]
    fn private_files() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        let store = open(&dir);
        store.save(&record("h", 1)).unwrap();
        store.journal("h").unwrap();
        let mode = |p: &str| fs::metadata(dir.join(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(""), 0o700);
        assert_eq!(mode("posts"), 0o700);
        assert_eq!(mode("done.jsonl"), 0o600);
        assert_eq!(mode("posts/h.json"), 0o600);
        assert_eq!(mode("posts/h.journal"), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_unicode_cannot_be_written() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let mut store = open(tmp.path());
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(b"/\xff"));
        let error = store.mark_done(&path, "h", 1).unwrap_err().to_string();
        assert!(error.contains("done.jsonl: "), "{error}");
        assert!(!store.is_done(&path));
        let mut bad = record("h", 1);
        bad.source = path;
        assert!(store.save(&bad).is_err());
    }

    #[test]
    fn records() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open(tmp.path());
        let [file, journal] = ["json", "journal"].map(|kind| store.post_file(A, kind));
        assert_eq!(store.in_progress().unwrap(), []);
        let mut packing = record(B, 1);
        packing.phase = Phase::Packing;
        packing.files.clear();
        let posting = record(A, 2);
        store.save(&posting).unwrap();
        store.save(&packing).unwrap();
        store.journal(A).unwrap();
        // What a killed run leaves of a write is not a record.
        fs::write(tmp.path().join("posts/.cc.json.1.0.tmp"), "{").unwrap();
        assert_eq!(
            store.in_progress().unwrap(),
            [packing.clone(), posting.clone()]
        );

        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"secret\":\"0008101820"), "{text}");
        assert!(text.contains("\"phase\":\"posting\""), "{text}");

        assert!(store.is_in_progress(A));
        store.remove(A).unwrap();
        assert!(!store.is_in_progress(A));
        assert!(!file.exists());
        assert!(!journal.exists());
        store.remove(A).unwrap();
        assert_eq!(store.in_progress().unwrap(), [packing]);
    }

    #[test]
    fn unreadable_records() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open(tmp.path());
        store.save(&record(A, 1)).unwrap();
        let file = store.post_file(A, "json");
        let good = fs::read_to_string(&file).unwrap();
        let secret: String = (0u8..32).map(|i| format!("{:02x}", i * 8)).collect();
        for text in [
            "{".to_string(),
            good.replace(&secret, "00"),
            good.replace(&secret, &"g".repeat(64)),
        ] {
            fs::write(&file, text).unwrap();
            let error = store.in_progress().unwrap_err().to_string();
            assert!(error.starts_with(&file.display().to_string()), "{error}");
        }
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert!(store.in_progress().is_err());
        assert!(store.remove(A).is_err());
        assert!(store.save(&record(A, 1)).is_err());
    }

    /// Folders are deleted by what a record says.
    #[test]
    fn records_that_are_not_trusted() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open(tmp.path());
        let good = record(A, 1);
        let upper = A.to_uppercase();
        let long = format!("{A}0");
        for name in [A, "..", "h", &upper, &long, &A.replace('0', "g")] {
            for hash in [name, B, "", "../x"] {
                let file = store.post_file(name, "json");
                let text = serde_json::to_string(&good).unwrap();
                let text = text.replace(
                    &format!("\"hash\":\"{A}\""),
                    &format!("\"hash\":\"{hash}\""),
                );
                fs::write(&file, text).unwrap();
                let read = store.in_progress();
                fs::remove_file(&file).unwrap();
                if (name, hash) == (A, A) {
                    assert_eq!(read.unwrap(), std::slice::from_ref(&good));
                } else {
                    let expected = format!("{}: wrong hash", file.display());
                    assert_eq!(read.unwrap_err().to_string(), expected, "{hash:?}");
                }
            }
        }
    }

    #[test]
    fn records_with_a_folder_of_another() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open(tmp.path());
        let file = store.post_file(A, "json");
        let folders = [
            PathBuf::new(),
            A.into(),
            tmp.path().into(),
            tmp.path().join(A).join(".."),
            tmp.path().join(B),
        ];
        for folder in folders {
            let mut bad = record(A, 1);
            bad.folder = folder;
            store.save(&bad).unwrap();
            let error = store.in_progress().unwrap_err().to_string();
            assert_eq!(error, format!("{}: wrong folder", file.display()));
        }
    }

    /// The files a record names are read and posted, and its sizes divide.
    #[test]
    fn records_that_would_post_something_else() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open(tmp.path());
        let file = store.post_file(A, "json");
        let volume = format!("{A}.7z.001");
        let read = |change: &dyn Fn(&mut Record)| {
            let mut changed = record(A, 1);
            change(&mut changed);
            store.save(&changed).unwrap();
            store.in_progress().map_err(|error| error.to_string())
        };
        let named = |names: &[&str]| {
            let file = |name: &&str| PostFile {
                name: (*name).into(),
                size: 5,
            };
            names.iter().map(file).collect::<Vec<_>>()
        };
        let refused = |change: &dyn Fn(&mut Record), message: &str| {
            let expected = format!("{}: {message}", file.display());
            assert_eq!(read(change).unwrap_err(), expected);
        };
        let recovery = format!("{A}.par2");
        read(&|record| record.files = named(&[&volume, &recovery])).unwrap();
        for name in [
            "",
            ".",
            "..",
            "id_ed25519",
            "../../id_ed25519",
            "/etc/hosts",
            &B.replace('f', "0"),
            &format!("{A}/x"),
            &format!("{A}/../../id_ed25519"),
            &format!("{A}\\..\\x"),
        ] {
            let files = named(&[&volume, name]);
            refused(&|record| record.files = files.clone(), "wrong file name");
        }
        refused(&|record| record.article_size = 0, "wrong article_size");
        refused(&|record| record.volume_size = 0, "wrong volume_size");
        for files in [named(&[]), named(&[&recovery])] {
            refused(&|record| record.files = files.clone(), "no archive volume");
        }
        // Not packed yet.
        let packing = |record: &mut Record| {
            record.phase = Phase::Packing;
            record.files.clear();
        };
        assert_eq!(read(&packing).unwrap().len(), 1);
    }

    #[test]
    fn one_program_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open(tmp.path());
        assert_eq!(refused(tmp.path()), "mcyenc is already running");
        store.save(&record(A, 1)).unwrap();
        // What a program has that is started at this moment.
        let _copy = store.lock.try_clone().unwrap();
        drop(store);
        assert_eq!(open(tmp.path()).in_progress().unwrap().len(), 1);
    }

    /// Like a share that knows no locks: nothing says that another program is
    /// running.
    #[test]
    fn a_folder_without_locks() {
        let tmp = tempfile::tempdir().unwrap();
        let log = Log::open(tmp.path()).unwrap();
        let no_locks = |_: &File| Err(TryLockError::Error(io::Error::other("no such thing")));
        let mut store = Store::open_with(tmp.path(), &log, no_locks).unwrap();
        store.mark_done(Path::new("/a"), "h", 1).unwrap();
        let logged = fs::read_to_string(tmp.path().join("mcyenc.log")).unwrap();
        let (_, line) = logged.split_once(' ').unwrap();
        let expected = format!("no lock on {}: no such thing\n", tmp.path().display());
        assert_eq!(line, expected);
        drop(store);

        let locked = Store::open(tmp.path(), &log).unwrap();
        assert!(locked.is_done(Path::new("/a")));
        // Nothing to say about a folder that has them.
        let after = fs::read_to_string(tmp.path().join("mcyenc.log")).unwrap();
        assert_eq!(after, logged);
    }

    #[test]
    fn errors() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("f"), "").unwrap();
        let file = tmp.path().join("f").display().to_string();
        assert!(refused(Path::new(&file)).starts_with(&file));
        let store = open(&tmp.path().join("s"));
        fs::create_dir(tmp.path().join("s/posts/h.journal")).unwrap();
        assert!(store.journal("h").is_err());
        fs::remove_dir_all(tmp.path().join("s/posts")).unwrap();
        assert!(store.in_progress().is_err());
    }

    #[test]
    fn journal() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open(tmp.path());
        let mut journal = store.journal("h").unwrap();
        assert_eq!(journal.attempt(1, 1), 0);
        assert_eq!(journal.ok(1, 1), None);
        journal.record_no(1, 1, 0).unwrap();
        assert_eq!(journal.attempt(1, 1), 1);
        journal.record_ok(1, 1, 1, 739_811).unwrap();
        assert_eq!(journal.ok(1, 1), Some((1, 739_811)));
        assert_eq!(journal.attempt(1, 1), 2);
        assert_eq!(journal.attempt(1, 2), 0);
        journal.record_ok(2, 7, 0, 5).unwrap();
        journal.sync().unwrap();
        assert_eq!(
            fs::read_to_string(tmp.path().join("posts/h.journal")).unwrap(),
            "no 1 1 0\nok 1 1 1 739811\nok 2 7 0 5\n"
        );

        let mut journal = store.journal("h").unwrap();
        assert_eq!(journal.ok(1, 1), Some((1, 739_811)));
        assert_eq!(journal.attempt(1, 1), 2);
        // Another attempt's refusal leaves the ok.
        journal.record_no(2, 7, 1).unwrap();
        assert_eq!(journal.ok(2, 7), Some((0, 5)));
        journal.record_no(1, 1, 1).unwrap();
        assert_eq!(journal.ok(1, 1), None);
        assert_eq!(journal.attempt(1, 1), 2);

        let journal = store.journal("h").unwrap();
        assert_eq!(journal.ok(1, 1), None);
        assert_eq!(journal.attempt(1, 1), 2);
        assert_eq!(journal.ok(2, 7), Some((0, 5)));
    }

    #[test]
    fn journal_with_lines_that_cannot_be_read() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open(tmp.path());
        let file = tmp.path().join("posts/h.journal");
        // The last line is cut in the middle of the size.
        fs::write(
            &file,
            "ok 1 1 0 10\n\nxx 1 2 0\nok 1 2 0\nok 1 a 0 1\nno 4294967296 2 0\nok 1 3 0 73",
        )
        .unwrap();
        let mut journal = store.journal("h").unwrap();
        assert_eq!(journal.ok(1, 1), Some((0, 10)));
        assert_eq!(journal.attempt(1, 2), 0);
        assert_eq!(journal.ok(1, 3), None);
        assert_eq!(journal.attempt(1, 3), 0);
        journal.record_ok(1, 3, 0, 7398).unwrap();
        assert_eq!(store.journal("h").unwrap().ok(1, 3), Some((0, 7398)));
    }

    #[test]
    fn a_wrong_type_does_not_quote_the_value() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open(tmp.path());
        store.save(&record(A, 1)).unwrap();
        let file = store.post_file(A, "json");
        let good = fs::read_to_string(&file).unwrap();
        for (from, to, expected) in [
            (
                "\"password\":\"pw\"",
                "\"password\":4711",
                "expected a string",
            ),
            ("\"created\":1", "\"created\":\"4711\"", "expected a number"),
            ("\"posting\"", "\"4711\"", "wrong value"),
        ] {
            fs::write(&file, good.replace(from, to)).unwrap();
            let error = store.in_progress().unwrap_err();
            let expected = format!("{}: line 1: {expected}", file.display());
            assert_eq!(error.to_string(), expected);
            assert!(!format!("{error:?}").contains("4711"), "{error:?}");
        }
    }

    #[test]
    fn a_secret_of_another_length_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open(tmp.path());
        store.save(&record(A, 1)).unwrap();
        let file = store.post_file(A, "json");
        let good = fs::read_to_string(&file).unwrap();
        let secret: String = (0u8..32).map(|i| format!("{:02x}", i * 8)).collect();
        for other in [secret[..63].to_string(), format!("{secret}0")] {
            fs::write(&file, good.replace(&secret, &other)).unwrap();
            assert!(store.in_progress().is_err(), "{}", other.len());
        }
    }

    #[test]
    fn debug_hides_the_password_and_the_secret() {
        let mut record = record("h", 1);
        record.password = "s3cret-password".into();
        record.secret = [211; 32];
        let text = format!("{record:?}");
        assert!(!text.contains("s3cret"), "{text}");
        assert!(!text.contains("211"), "{text}");
        assert!(text.contains("password: \"***\""), "{text}");
        assert!(text.contains("secret: \"***\""), "{text}");
        assert!(text.contains("hash: \"h\""), "{text}");
    }
}
