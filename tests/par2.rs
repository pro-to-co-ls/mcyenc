//! The recovery files, held against par2cmdline.

mod common;

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use mcyenc::names::volume_name;
use mcyenc::par2::{Ctl, Layout, Par2Error, complete, create, layout, progress_total};
use mcyenc::types::PostFile;
use tempfile::TempDir;

const HASH: &str = "0123456789abcdef0123456789abcdef";
const ARTICLE: u64 = 4_000;
const VOLUME: u64 = 32_000;
const MEMORY: usize = 512 << 20;

/// An archive of random bytes in a folder of its own.
struct Post {
    dir: TempDir,
    volumes: Vec<PostFile>,
    layout: Layout,
}

impl Post {
    fn new(archive: u64, percent: u8) -> Self {
        Self::with_sizes(archive, VOLUME, ARTICLE, percent)
    }

    fn with_sizes(archive: u64, volume_size: u64, article_size: u64, percent: u8) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let total = archive.div_ceil(volume_size).max(1) as u32;
        let volumes: Vec<PostFile> = (0..total)
            .map(|at| PostFile {
                name: volume_name(HASH, at + 1, total),
                size: volume_size.min(archive - u64::from(at) * volume_size),
            })
            .collect();
        for (seed, volume) in volumes.iter().enumerate() {
            let bytes = noise(seed as u64, volume.size as usize);
            fs::write(dir.path().join(&volume.name), bytes).unwrap();
        }
        let layout = layout(HASH, &volumes, volume_size, article_size, percent);
        Self {
            dir,
            volumes,
            layout,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn volume(&self, at: usize) -> PathBuf {
        self.path(&self.volumes[at].name)
    }

    fn create(&self) -> Result<(), Par2Error> {
        self.create_with(&AtomicBool::new(false), &|_, _| {}, MEMORY)
    }

    fn create_with(
        &self,
        stop: &AtomicBool,
        progress: &(dyn Fn(u64, u64) + Sync),
        memory: usize,
    ) -> Result<(), Par2Error> {
        let ctl = Ctl {
            stop,
            progress,
            memory,
        };
        create(self.dir.path(), &self.volumes, &self.layout, &ctl)
    }

    fn is_complete(&self) -> bool {
        complete(self.dir.path(), &self.layout)
    }

    fn recovery_files(&self) -> Vec<Vec<u8>> {
        let files = self.layout.files.iter();
        files
            .map(|file| fs::read(self.path(&file.name)).unwrap())
            .collect()
    }

    /// Runs par2cmdline on the set and fails with what it said.
    fn par2(&self, program: &Path, command: &str) {
        let index = self.path(&self.layout.files[0].name);
        let output = Command::new(program)
            .arg(command)
            .arg(index)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "par2 {command}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Has par2cmdline undo what `damage` does to the volumes.
    fn repairs(&self, damage: impl FnOnce()) {
        let Some(par2) = common::par2() else { return };
        self.create().unwrap();
        let volumes = 0..self.volumes.len();
        let read = |at| fs::read(self.volume(at)).unwrap();
        let whole: Vec<Vec<u8>> = volumes.clone().map(read).collect();
        damage();
        self.par2(&par2, "repair");
        for at in volumes {
            assert!(read(at) == whole[at], "volume {at}");
        }
    }

    fn remove_volumes(&self) {
        for at in 0..self.volumes.len() {
            fs::remove_file(self.volume(at)).unwrap();
        }
    }
}

/// Repeatable random bytes.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    let mut bytes = Vec::with_capacity(len + 8);
    while bytes.len() < len {
        // SplitMix64.
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut word = state;
        word = (word ^ (word >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        word = (word ^ (word >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        bytes.extend((word ^ (word >> 31)).to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}

/// Three volumes and a short one of an odd size.
const SEVERAL: u64 = 3 * VOLUME + 4_999;

#[test]
fn par2_accepts() {
    let Some(par2) = common::par2() else { return };
    // One byte; the first 16 KiB, which have a checksum of their own, and one
    // byte more; several volumes.
    for archive in [1, 16 * 1024, 16 * 1024 + 1, SEVERAL] {
        let post = Post::new(archive, 10);
        post.create().unwrap();
        post.par2(&par2, "verify");
    }
}

#[test]
fn par2_repairs() {
    let post = Post::new(SEVERAL, 20);
    // 3 of the 6 recovery slices for the bytes cut out, 2 for the volume.
    post.repairs(|| {
        let mut cut = fs::read(post.volume(1)).unwrap();
        cut.drain(8_000..20_000);
        fs::write(post.volume(1), cut).unwrap();
        fs::remove_file(post.volume(3)).unwrap();
    });
}

/// With nothing left of the archive, every recovery slice is needed, and each
/// has to be right.
#[test]
fn par2_repairs_from_recovery_slices_alone() {
    let post = Post::new(SEVERAL, 100);
    post.repairs(|| post.remove_volumes());
}

/// A slice is computed in blocks of 32 KiB: here two and a smaller one.
#[test]
fn par2_repairs_large_slices() {
    let post = Post::with_sizes(200_001, 144_000, 72_000, 100);
    assert_eq!(post.layout.slice_size, 72_000);
    post.repairs(|| post.remove_volumes());
}

/// More than 2,000 articles, each a slice: a tenth of them damaged, spread
/// over the whole post, takes every recovery slice there is.
#[test]
fn par2_repairs_a_tenth_of_the_articles() {
    let post = Post::with_sizes(3_000 * 400, 512 * 400, 400, 10);
    assert_eq!(post.layout.slice_size, 400);
    assert_eq!(post.layout.input_slices, 3_000);
    assert_eq!(post.layout.recovery_slices, 300);
    post.repairs(|| {
        let mut slice = 0;
        for at in 0..post.volumes.len() {
            let mut bytes = fs::read(post.volume(at)).unwrap();
            for article in bytes.chunks_mut(400) {
                if slice % 10 == 0 {
                    article[0] ^= 1;
                }
                slice += 1;
            }
            fs::write(post.volume(at), bytes).unwrap();
        }
        assert_eq!(slice, 3_000);
    });
}

/// The most input slices PAR2 has, the first and the last of them damaged.
#[test]
fn par2_repairs_the_most_slices() {
    let post = Post::with_sizes(32_768 * 64, 512 * 64, 64, 1);
    assert_eq!(post.layout.slice_size, 64);
    assert_eq!(post.layout.input_slices, 32_768);
    post.repairs(|| {
        let last = post.volumes.len() - 1;
        for (at, byte) in [(0, 0), (last, 512 * 64 - 1)] {
            let mut bytes = fs::read(post.volume(at)).unwrap();
            bytes[byte] ^= 1;
            fs::write(post.volume(at), bytes).unwrap();
        }
    });
}

/// A big post has recovery files numbered past 999. par2 has to find them:
/// with the archive gone it needs the slices of every one.
#[test]
fn par2_finds_recovery_files_numbered_past_999() {
    let post = Post::with_sizes(1_100 * 4, 1_100 * 4, 4, 100);
    let last = post.layout.files.last().unwrap();
    assert_eq!(last.name, format!("{HASH}.vol1023+077.par2"));
    post.repairs(|| post.remove_volumes());
}

/// The slices are then computed in many ranges, and the volumes read a few
/// slices at a time.
#[test]
fn small_memory() {
    // Less than two bytes a slice is not enough for a word.
    for (archive, memory) in [(SEVERAL, 4 * 1024), (100, 1)] {
        let post = Post::new(archive, 20);
        post.create().unwrap();
        let expected = post.recovery_files();
        post.create_with(&AtomicBool::new(false), &|_, _| {}, memory)
            .unwrap();
        assert!(post.recovery_files() == expected, "{memory} bytes");
    }
}

#[test]
fn same_output() {
    let post = Post::new(SEVERAL, 20);
    post.create().unwrap();
    let first = post.recovery_files();
    post.create().unwrap();
    assert!(post.recovery_files() == first);
}

/// By their IDs read as little-endian numbers. par2cmdline takes them in any
/// order, other programs may not.
#[test]
fn volumes_are_in_the_order_of_their_ids() {
    let post = Post::new(SEVERAL, 20);
    post.create().unwrap();
    let index = fs::read(post.path(&post.layout.files[0].name)).unwrap();
    // Behind the header, the slice size and the number of files.
    let ids = index[76..76 + 4 * 16].chunks(16);
    assert!(ids.is_sorted_by_key(|id| id.iter().rev().collect::<Vec<_>>()));
}

#[test]
fn sizes_match() {
    let sizes = [
        1,
        3,
        4,
        ARTICLE - 1,
        ARTICLE,
        ARTICLE + 1,
        VOLUME,
        VOLUME + 1,
        SEVERAL,
    ];
    for archive in sizes {
        for percent in [1, 100] {
            let post = Post::new(archive, percent);
            post.create().unwrap();
            for file in &post.layout.files {
                let size = fs::metadata(post.path(&file.name)).unwrap().len();
                assert_eq!(size, file.size, "{} of {archive} bytes", file.name);
            }
            // No other file is left behind.
            let files = fs::read_dir(post.dir.path()).unwrap().count();
            assert_eq!(files, post.volumes.len() + post.layout.files.len());
        }
    }
}

/// The volumes are read twice: for the checksums and for the slices.
#[test]
fn progress_reaches_the_end() {
    let post = Post::new(SEVERAL, 20);
    let seen = Mutex::new(Vec::new());
    let progress = |done, of| seen.lock().unwrap().push((done, of));
    post.create_with(&AtomicBool::new(false), &progress, 4 * 1024)
        .unwrap();
    let seen = seen.into_inner().unwrap();
    let total = progress_total(&post.volumes);
    assert_eq!(total, 2 * SEVERAL);
    assert!(seen.is_sorted());
    assert!(seen.iter().all(|(_, of)| *of == total));
    assert_eq!(seen.last(), Some(&(total, total)));
}

#[test]
fn empty_volume() {
    let post = Post::new(0, 10);
    assert_eq!(post.volumes[0].size, 0);
    post.create().unwrap();
    assert!(post.is_complete());
}

#[cfg(unix)]
#[test]
fn recovery_files_are_for_the_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let post = Post::new(SEVERAL, 20);
    post.create().unwrap();
    for file in &post.layout.files {
        let found = fs::metadata(post.path(&file.name)).unwrap();
        assert_eq!(found.permissions().mode() & 0o777, 0o600, "{}", file.name);
    }
}

#[test]
fn stops() {
    let post = Post::new(SEVERAL, 20);
    let stop = AtomicBool::new(true);
    let stopped = post.create_with(&stop, &|_, _| {}, MEMORY);
    assert!(matches!(stopped, Err(Par2Error::Stopped)));
    assert!(!post.is_complete());

    // While the slices are computed.
    let stop = AtomicBool::new(false);
    let progress = |done, of| stop.store(done > of / 2, Ordering::Relaxed);
    let stopped = post.create_with(&stop, &progress, 4 * 1024);
    assert!(matches!(stopped, Err(Par2Error::Stopped)));
    assert!(!post.is_complete());
    // What was written has no final name yet.
    for file in &post.layout.files {
        assert!(!post.path(&file.name).exists(), "{}", file.name);
    }

    post.create().unwrap();
    assert!(post.is_complete());
}

#[test]
fn missing_volume() {
    let post = Post::new(SEVERAL, 20);
    fs::remove_file(post.volume(2)).unwrap();
    let Err(Par2Error::Io(error)) = post.create() else {
        panic!("created without a volume");
    };
    assert_eq!(error.kind(), ErrorKind::NotFound);
    assert!(error.to_string().contains(&post.volumes[2].name), "{error}");
    assert!(!post.is_complete());
}

#[test]
fn volume_of_another_size() {
    let post = Post::new(SEVERAL, 20);
    fs::write(post.volume(3), [0; 5_000]).unwrap();
    let Err(Par2Error::Io(error)) = post.create() else {
        panic!("created from another volume");
    };
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    let text = format!("{}: 5000 bytes, not 4999", post.volume(3).display());
    assert_eq!(error.to_string(), text);
    assert!(!post.is_complete());
}

/// A folder in the place of `name` stops `create`, which says where.
fn assert_blocked(post: &Post, name: &str) {
    let path = post.path(name);
    fs::create_dir(&path).unwrap();
    let Err(Par2Error::Io(error)) = post.create() else {
        panic!("created over a folder");
    };
    let place = format!("{}: ", path.display());
    assert!(error.to_string().starts_with(&place), "{error}");
    assert!(!post.is_complete());
}

#[test]
fn temporary_file_that_cannot_be_written() {
    let post = Post::new(SEVERAL, 20);
    assert_blocked(&post, &format!("{}.tmp", post.layout.files[1].name));
}

#[test]
fn file_that_cannot_be_renamed() {
    let post = Post::new(SEVERAL, 20);
    assert_blocked(&post, &post.layout.files[1].name);
}

#[test]
fn complete_needs_every_file_whole() {
    let post = Post::new(SEVERAL, 20);
    assert!(!post.is_complete());
    post.create().unwrap();
    assert!(post.is_complete());

    let last = post.path(&post.layout.files.last().unwrap().name);
    let bytes = fs::read(&last).unwrap();
    fs::write(&last, &bytes[1..]).unwrap();
    assert!(!post.is_complete());
    fs::write(&last, bytes).unwrap();
    assert!(post.is_complete());
    fs::remove_file(last).unwrap();
    assert!(!post.is_complete());
}

/// `cargo test --release --locked --test par2 -- --ignored --nocapture`
#[test]
#[ignore = "takes 1 GiB of disk and a release build"]
fn throughput() {
    const ARCHIVE: u64 = 1 << 30;
    let post = Post::with_sizes(ARCHIVE, 716_800 * 64, 716_800, 10);
    let start = Instant::now();
    post.create().unwrap();
    let seconds = start.elapsed().as_secs_f64();
    println!(
        "{:.0} MB/s: {} recovery slices for {} input slices of {} bytes in {seconds:.2} s",
        ARCHIVE as f64 / 1e6 / seconds,
        post.layout.recovery_slices,
        post.layout.input_slices,
        post.layout.slice_size,
    );
}
