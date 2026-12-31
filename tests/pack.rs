//! The archive, read back with the crate that wrote it and with 7-Zip.

mod common;

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use mcyenc::pack::{Ctl, PackError, archive_bound, pack, volume_size};
use mcyenc::types::{PostFile, SourceFile};
use proptest::prelude::*;
use sevenz_rust2::{ArchiveReader, Password};
use tempfile::TempDir;

const PASSWORD: &str = "aB3dE5fG7hJ9";
const HASH: &str = "0123456789abcdef";
/// Larger than any tree here.
const ONE_VOLUME: u64 = 10 << 20;
/// Cuts the trees here into several volumes.
const SMALL_VOLUME: u64 = 1000;

type Tree = Vec<(&'static str, Vec<u8>)>;

/// Bytes with no pattern an archive could keep visible.
fn noise(size: usize) -> Vec<u8> {
    let mut state = size as u32;
    let mut next = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    };
    (0..size).map(|_| next()).collect()
}

/// Sizes around the 16 bytes of an AES block, and one of several volumes.
fn movie() -> Tree {
    vec![
        ("Movie B/movie.mkv", noise(5000)),
        ("Movie B/Subs/en.srt", noise(16)),
        ("Movie B/Subs/nl.srt", noise(17)),
        ("Movie B/one byte.nfo", noise(1)),
    ]
}

fn with_an_empty_file() -> Tree {
    vec![
        ("Movie B/a.nfo", noise(300)),
        ("Movie B/empty.nfo", Vec::new()),
        ("Movie B/z.nfo", noise(15)),
    ]
}

fn only_empty_files() -> Tree {
    vec![("Empty/a", Vec::new()), ("Empty/Sub/b", Vec::new())]
}

fn oddly_named() -> Tree {
    let mut tree = vec![
        ("Müller & Söhne/it's a file, (1).txt", noise(40)),
        ("Müller & Söhne/日本語 фильм.mkv", noise(41)),
        ("Müller & Söhne/emoji 🎬.mkv", noise(42)),
    ];
    // Windows has no files of these names.
    if cfg!(not(windows)) {
        tree.push(("Müller & Söhne/\"quoted\" <tag>.txt", noise(43)));
        tree.push(("Müller & Söhne/what? 10:30 *.txt", noise(44)));
    }
    tree
}

/// The files of a tree on disk. Their names there are numbers: an archive
/// has only what `SourceFile::entry` says.
fn write_tree<N: AsRef<str>>(dir: &Path, tree: &[(N, Vec<u8>)]) -> Vec<SourceFile> {
    let write = |(number, (entry, content)): (usize, &(N, Vec<u8>))| {
        let path = dir.join(format!("source-{number}"));
        fs::write(&path, content).unwrap();
        SourceFile {
            id: file_id(&path),
            path,
            entry: entry.as_ref().to_owned(),
            size: content.len() as u64,
        }
    };
    tree.iter().enumerate().map(write).collect()
}

/// Which file is at a path, as a listing sees it.
fn file_id(path: &Path) -> Option<(u64, u64)> {
    let found = fs::symlink_metadata(path).ok()?;
    mcyenc::dirs::file_id(&found)
}

fn pack_quietly(
    files: &[SourceFile],
    dir: &Path,
    volume_size: u64,
) -> Result<Vec<PostFile>, PackError> {
    let ctl = Ctl {
        stop: &AtomicBool::new(false),
        progress: &|_| {},
    };
    pack(files, PASSWORD, dir, HASH, volume_size, &ctl)
}

/// A tree, packed.
struct Packed {
    source: TempDir,
    dir: TempDir,
    files: Vec<SourceFile>,
    volumes: Vec<PostFile>,
}

impl Packed {
    fn new<N: AsRef<str>>(tree: &[(N, Vec<u8>)], volume_size: u64) -> Packed {
        let source = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let files = write_tree(source.path(), tree);
        let volumes = pack_quietly(&files, dir.path(), volume_size).unwrap();
        Packed {
            source,
            dir,
            files,
            volumes,
        }
    }

    fn first_volume(&self) -> PathBuf {
        self.dir.path().join(&self.volumes[0].name)
    }

    /// The volumes one after the other, which is the archive.
    fn bytes(&self) -> Vec<u8> {
        let read = |volume: &PostFile| {
            let bytes = fs::read(self.dir.path().join(&volume.name)).unwrap();
            assert_eq!(bytes.len() as u64, volume.size);
            bytes
        };
        self.volumes.iter().flat_map(read).collect()
    }

    fn open(&self, password: &str) -> Result<ArchiveReader<Cursor<Vec<u8>>>, sevenz_rust2::Error> {
        ArchiveReader::new(Cursor::new(self.bytes()), Password::new(password))
    }

    fn total(&self) -> u64 {
        self.volumes.iter().map(|volume| volume.size).sum()
    }

    /// `archive_bound` is not below the archive's size, and not far above it.
    fn check_bound(&self) {
        let total = self.total();
        let bound = archive_bound(&self.files);
        assert!(total <= bound, "{total} > {bound}");
        let most = 1024 * self.files.len() as u64 + 4096;
        assert!(bound - total <= most, "{bound} is far above {total}");
    }
}

/// `7zz t` accepts the archive and `7zz x` restores the tree, and nothing
/// else.
fn restored_by_7zip(tree: &Tree, volume_size: u64) {
    let Some(program) = common::seven_zip() else {
        return;
    };
    let packed = Packed::new(tree, volume_size);
    let target = packed.source.path().join("restored");
    let run = |command: &str| {
        let output = Command::new(&program)
            .arg(command)
            .arg(format!("-p{PASSWORD}"))
            .arg(format!("-o{}", target.display()))
            .arg("-y")
            .arg(packed.first_volume())
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "{command}: {log}");
        assert!(!log.contains("WARNING"), "{command}: {log}");
    };
    run("t");
    run("x");
    for (entry, content) in tree {
        assert_eq!(&fs::read(target.join(entry)).unwrap(), content, "{entry}");
    }
    assert_eq!(count_files(&target), tree.len());
}

fn count_files(dir: &Path) -> usize {
    let count = |entry: std::io::Result<fs::DirEntry>| {
        let path = entry.unwrap().path();
        if path.is_dir() { count_files(&path) } else { 1 }
    };
    fs::read_dir(dir).unwrap().map(count).sum()
}

#[test]
fn reads_back() {
    let tree = movie();
    for volume_size in [ONE_VOLUME, SMALL_VOLUME] {
        let packed = Packed::new(&tree, volume_size);
        let mut seen = Vec::new();
        packed
            .open(PASSWORD)
            .unwrap()
            .for_each_entries(|entry, reader| {
                let mut content = Vec::new();
                reader.read_to_end(&mut content)?;
                seen.push((entry.name.clone(), content));
                Ok(true)
            })
            .unwrap();
        let expected: Vec<_> = tree
            .iter()
            .map(|(name, content)| (name.to_string(), content.clone()))
            .collect();
        assert_eq!(seen, expected);
    }
}

#[test]
fn volume_names() {
    let one = Packed::new(&movie(), ONE_VOLUME);
    assert_eq!(one.volumes.len(), 1);
    assert_eq!(one.volumes[0].name, format!("{HASH}.7z"));

    let several = Packed::new(&movie(), SMALL_VOLUME);
    let (last, full) = several.volumes.split_last().unwrap();
    assert!(full.len() >= 5);
    for (index, volume) in full.iter().enumerate() {
        assert_eq!(volume.name, format!("{HASH}.7z.{:03}", index + 1));
        assert_eq!(volume.size, SMALL_VOLUME);
    }
    assert_eq!(last.name, format!("{HASH}.7z.{:03}", full.len() + 1));
    assert!(last.size <= SMALL_VOLUME);
}

#[test]
fn wrong_password() {
    let packed = Packed::new(&movie(), ONE_VOLUME);
    assert!(packed.open("another").is_err());
}

#[test]
fn names_hidden() {
    let packed = Packed::new(&movie(), SMALL_VOLUME);
    let bytes = packed.bytes();
    let holds = |needle: &[u8]| bytes.windows(needle.len()).any(|window| window == needle);
    // The format's own signature is there: the search finds what is there.
    assert!(holds(b"7z\xBC\xAF\x27\x1C"));
    for name in ["Movie B", "movie.mkv", "Subs", "en.srt", "one byte.nfo"] {
        let utf16: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(!holds(name.as_bytes()), "{name}");
        assert!(!holds(&utf16), "{name}");
    }
    // Compression alone hides a name from that search. Nothing is listed
    // without the password.
    assert!(packed.open("").is_err());
}

#[test]
fn sevenzip_opens() {
    restored_by_7zip(&movie(), ONE_VOLUME);
    restored_by_7zip(&movie(), SMALL_VOLUME);
}

#[test]
fn empty_files() {
    for volume_size in [ONE_VOLUME, 100] {
        restored_by_7zip(&with_an_empty_file(), volume_size);
        restored_by_7zip(&only_empty_files(), volume_size);
    }
}

/// As 7-Zip writes them, for the unpackers that expect that.
#[test]
fn empty_files_have_no_data() {
    let packed = Packed::new(&with_an_empty_file(), ONE_VOLUME);
    let reader = packed.open(PASSWORD).unwrap();
    let with_data = reader.archive().files.iter().map(|entry| entry.has_stream);
    assert_eq!(with_data.collect::<Vec<_>>(), [true, false, true]);
}

#[test]
fn odd_names() {
    restored_by_7zip(&oddly_named(), ONE_VOLUME);
}

#[test]
fn no_times() {
    let packed = Packed::new(&with_an_empty_file(), ONE_VOLUME);
    let reader = packed.open(PASSWORD).unwrap();
    assert_eq!(reader.archive().files.len(), 3);
    for entry in &reader.archive().files {
        assert!(!entry.has_last_modified_date, "{}", entry.name);
        assert!(!entry.has_creation_date, "{}", entry.name);
        assert!(!entry.has_access_date, "{}", entry.name);
        assert!(!entry.has_windows_attributes, "{}", entry.name);
    }
}

#[test]
fn bound_holds() {
    let trees = [
        movie(),
        with_an_empty_file(),
        only_empty_files(),
        oddly_named(),
    ];
    for tree in trees {
        Packed::new(&tree, SMALL_VOLUME).check_bound();
    }
}

/// So many files that the fixed part of the bound cannot hide a share for
/// each that is too low, once with names of almost nothing and once with long
/// ones that do not compress.
#[test]
fn bound_holds_for_many_files() {
    let short = |number: usize| number.to_string();
    let long = |number: usize| -> String {
        let bytes = noise(400 + number);
        let (pairs, _) = bytes.as_chunks();
        let units = pairs.iter().map(|pair| u16::from_le_bytes(*pair));
        char::decode_utf16(units).filter_map(Result::ok).collect()
    };
    let names: [Vec<String>; 2] = [(0..300).map(short).collect(), (0..300).map(long).collect()];
    for names in names {
        let tree: Vec<_> = names.into_iter().map(|name| (name, noise(1))).collect();
        Packed::new(&tree, ONE_VOLUME).check_bound();
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn bound_holds_for_random_trees(
        tree in prop::collection::vec(
            ("[^\\x00]{1,60}", prop::collection::vec(any::<u8>(), 0..2000)),
            1..12,
        ),
    ) {
        Packed::new(&tree, SMALL_VOLUME).check_bound();
    }
}

/// The archive is larger than its source, so its volumes are counted from its
/// bound: a source of exactly 100 volumes would make 101.
#[test]
fn at_most_100_volumes() {
    const ARTICLE: u64 = 10;
    const HUNDRED: u64 = 100 * 64 * ARTICLE;
    let source = tempfile::tempdir().unwrap();
    let tree = |size: u64| write_tree(source.path(), &[("F/a", noise(size as usize))]);
    let overhead = archive_bound(&tree(0));

    let exact = HUNDRED - overhead;
    assert_eq!(archive_bound(&tree(exact)), HUNDRED);
    // The bound grows by whole AES blocks: one byte more is 16 above.
    assert_eq!(archive_bound(&tree(exact + 1)), HUNDRED + 16);

    for (size, volume) in [(exact, 640), (exact + 1, 1280), (HUNDRED, 1280)] {
        let dir = tempfile::tempdir().unwrap();
        let files = tree(size);
        let chosen = volume_size(archive_bound(&files), ARTICLE);
        assert_eq!(chosen, volume, "{size}");
        let volumes = pack_quietly(&files, dir.path(), chosen).unwrap();
        assert!(volumes.len() <= 100, "{size}: {}", volumes.len());
    }
}

/// Packing a tree of two files with the size of the second changed gives
/// what `pack` made of it, and the second file's path.
fn pack_with_size(content: usize, listed: u64) -> (Result<Vec<PostFile>, PackError>, PathBuf) {
    let source = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let tree = [("F/a", noise(50)), ("F/b", noise(content))];
    let mut files = write_tree(source.path(), &tree);
    files[1].size = listed;
    let path = files[1].path.clone();
    (pack_quietly(&files, dir.path(), ONE_VOLUME), path)
}

/// The file at a listed path is another one by the time it is packed: a link
/// to a file elsewhere, or a file put in its place, of the same size.
#[cfg(unix)]
#[test]
fn replaced_after_the_listing() {
    for by_link in [true, false] {
        let source = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let files = write_tree(source.path(), &[("F/a", noise(50)), ("F/b", noise(60))]);
        let elsewhere = source.path().join("elsewhere");
        fs::write(&elsewhere, vec![7; 60]).unwrap();
        let listed = &files[1].path;
        fs::remove_file(listed).unwrap();
        if by_link {
            std::os::unix::fs::symlink(&elsewhere, listed).unwrap();
        } else {
            fs::rename(&elsewhere, listed).unwrap();
        }
        let result = pack_quietly(&files, dir.path(), ONE_VOLUME);
        let Err(PackError::Changed(changed)) = result else {
            panic!("link {by_link}: {result:?}");
        };
        assert_eq!(&changed, listed);
    }
}

#[test]
fn changed() {
    for (content, listed) in [(99, 100), (101, 100), (0, 100), (100, 0)] {
        let (result, path) = pack_with_size(content, listed);
        let Err(PackError::Changed(changed)) = result else {
            panic!("{content} for {listed}: {result:?}");
        };
        assert_eq!(changed, path);
    }
    assert!(pack_with_size(100, 100).0.is_ok());
}

/// The path and the kind of the I/O error `pack` ends with.
fn io_error(result: Result<Vec<PostFile>, PackError>) -> (PathBuf, std::io::Error) {
    match result {
        Err(PackError::Io { path, source }) => (path, source),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_file_that_cannot_be_read() {
    let source = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let folder = source.path().join("folder");
    fs::create_dir(&folder).unwrap();
    for path in [source.path().join("gone"), folder] {
        let files = [SourceFile {
            id: file_id(&path),
            path: path.clone(),
            entry: "F/a".into(),
            size: 10,
        }];
        let result = pack_quietly(&files, dir.path(), ONE_VOLUME);
        assert_eq!(io_error(result).0, path);
    }
}

#[test]
fn a_volume_that_cannot_be_written() {
    let source = tempfile::tempdir().unwrap();
    let gone = source.path().join("gone");
    let files = write_tree(source.path(), &movie());
    let result = pack_quietly(&files, &gone, SMALL_VOLUME);
    assert_eq!(io_error(result).0, gone);

    // A folder where a volume goes: the third is written with the data, the
    // second of the small ones with the header.
    for (tree, volume_size, number) in [(movie(), SMALL_VOLUME, 3), (only_empty_files(), 100, 2)] {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(format!("{HASH}.7z.{number:03}"))).unwrap();
        let files = write_tree(source.path(), &tree);
        let result = pack_quietly(&files, dir.path(), volume_size);
        assert_eq!(io_error(result).0, dir.path());
    }
}

#[test]
fn no_password() {
    let source = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let files = write_tree(source.path(), &movie());
    let ctl = Ctl {
        stop: &AtomicBool::new(false),
        progress: &|_| {},
    };
    let result = pack(&files, "", dir.path(), HASH, ONE_VOLUME, &ctl);
    assert!(matches!(result, Err(PackError::Archive(_))), "{result:?}");
}

#[test]
fn stopped_before_the_first_read() {
    let source = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let files = write_tree(source.path(), &movie());
    let ctl = Ctl {
        stop: &AtomicBool::new(true),
        progress: &|done| panic!("read {done} bytes"),
    };
    let result = pack(&files, PASSWORD, dir.path(), HASH, ONE_VOLUME, &ctl);
    assert!(matches!(result, Err(PackError::Stopped)), "{result:?}");
}

#[test]
fn stopped_within_a_file() {
    let source = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let files = write_tree(source.path(), &[("F/a", vec![0; (2 << 20) + 1])]);
    let stop = AtomicBool::new(false);
    let seen = Mutex::new(Vec::new());
    let ctl = Ctl {
        stop: &stop,
        progress: &|done| {
            seen.lock().unwrap().push(done);
            stop.store(true, Ordering::Relaxed);
        },
    };
    let result = pack(&files, PASSWORD, dir.path(), HASH, ONE_VOLUME, &ctl);
    assert!(matches!(result, Err(PackError::Stopped)), "{result:?}");
    let seen = seen.into_inner().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(seen[0] <= 1 << 20);
}

#[test]
fn progress() {
    let source = tempfile::tempdir().unwrap();
    let large = vec![0; (2 << 20) + 1];
    let trees = [
        (
            vec![("F/a", noise(50)), ("F/b", large), ("F/c", noise(7))],
            (2 << 20) + 58,
        ),
        (only_empty_files(), 0),
    ];
    for (tree, total) in trees {
        let dir = tempfile::tempdir().unwrap();
        let files = write_tree(source.path(), &tree);
        let seen = Mutex::new(Vec::new());
        let ctl = Ctl {
            stop: &AtomicBool::new(false),
            progress: &|done| seen.lock().unwrap().push(done),
        };
        pack(&files, PASSWORD, dir.path(), HASH, ONE_VOLUME, &ctl).unwrap();
        let seen = seen.into_inner().unwrap();
        assert!(seen.is_sorted(), "{seen:?}");
        assert_eq!(seen.last(), Some(&total));
    }
}
