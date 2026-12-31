//! The encrypted archive: 7z, in volumes, readable with the password alone.

mod split;

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use sevenz_rust2::encoder_options::AesEncoderOptions;
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, EncoderMethod, Error};

use crate::dirs;
use crate::types::{PostFile, SourceFile};
use split::SplitWriter;

const ARTICLES_PER_VOLUME: u64 = 64;
const MAX_VOLUMES: u64 = 100;

/// The most read from a file at once.
const CHUNK: usize = 1 << 20;

/// AES works on blocks of this many bytes and fills up the last one.
const AES_BLOCK: u64 = 16;

/// How the caller of `pack` stops it and follows it.
pub struct Ctl<'a> {
    pub stop: &'a AtomicBool,
    /// Takes the source bytes read so far, of all files.
    pub progress: &'a (dyn Fn(u64) + Sync),
}

#[derive(Debug, thiserror::Error)]
pub enum PackError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{}: changed while packing", .0.display())]
    Changed(PathBuf),
    #[error("stopped")]
    Stopped,
    #[error("archive: {0}")]
    Archive(String),
}

/// The size of a volume: 64 articles, doubled until the archive fits in 100
/// volumes. Callers pass `archive_bound(files)`: the archive is larger than
/// its source, and a source of exactly 100 volumes would make 101.
pub fn volume_size(archive_bytes: u64, article_size: u64) -> u64 {
    let mut size = article_size * ARTICLES_PER_VOLUME;
    while archive_bytes.div_ceil(size) > MAX_VOLUMES {
        size *= 2;
    }
    size
}

/// What the archive of `files` takes at most, known before it is written.
pub fn archive_bound(files: &[SourceFile]) -> u64 {
    // At the start of the archive: signature, version, place of the header.
    const SIGNATURE_HEADER: u64 = 32;
    // At its end, in clear: where the encrypted header is, how large it is,
    // its salt and its IV. 113 bytes with every number at its longest.
    const HEADER_POINTER: u64 = 128;
    // What the header has once: the marks and counts of its lists, 81 bytes
    // with every number at its longest.
    const HEADER_FIXED: u64 = 96;
    // What it has for each file besides the name: three sizes of up to 9
    // bytes, two CRCs of 4, the methods with their salt and IV in 45, the 2
    // bytes that end the name and 2 bits for an empty file. 83 bytes.
    const HEADER_PER_FILE: u64 = 88;
    // The end mark of the header's compression and what its coder still
    // holds then.
    const LZMA_END: u64 = 32;

    let data: u64 = files
        .iter()
        .map(|file| file.size.next_multiple_of(AES_BLOCK))
        .sum();
    // Names are UTF-16, 2 bytes a unit.
    let names: u64 = files
        .iter()
        .map(|file| 2 * file.entry.encode_utf16().count() as u64)
        .sum();
    let header = HEADER_FIXED + HEADER_PER_FILE * files.len() as u64 + names;
    // Compressing the header makes it larger when it holds no pattern. LZMA
    // codes such a byte as 9 bits, and its adaptive model spends at most
    // 1.023 bits on each on average: 15% more. A quarter covers it.
    let compressed = header + header / 4 + LZMA_END;
    SIGNATURE_HEADER + data + compressed.next_multiple_of(AES_BLOCK) + HEADER_POINTER
}

/// Writes `files` into an archive in `dir`: contents stored, everything
/// encrypted, names included, no times and no attributes. After an error the
/// volumes written so far are still there.
pub fn pack(
    files: &[SourceFile],
    password: &str,
    dir: &Path,
    hash: &str,
    volume_size: u64,
    ctl: &Ctl,
) -> Result<Vec<PostFile>, PackError> {
    write_archive(files, password, dir, hash, volume_size, ctl).map_err(|error| match error {
        // `Source` hands its own errors through the archive writer. Every
        // other I/O error is of a volume.
        Error::Io(source, _) => source.downcast().unwrap_or_else(|source| PackError::Io {
            path: dir.to_owned(),
            source,
        }),
        other => PackError::Archive(other.to_string()),
    })
}

fn write_archive(
    files: &[SourceFile],
    password: &str,
    dir: &Path,
    hash: &str,
    volume_size: u64,
    ctl: &Ctl,
) -> Result<Vec<PostFile>, Error> {
    let mut archive = ArchiveWriter::new(SplitWriter::create(dir, hash, volume_size)?)?;
    // The first method is the last one applied. One set of options for the
    // whole archive: its key takes 2^19 rounds of SHA-256 and is computed
    // once.
    let encryption = AesEncoderOptions::new(password.into());
    archive.set_content_methods(vec![encryption.into(), EncoderMethod::COPY.into()]);
    archive.set_encrypt_header(true);

    let mut before = 0;
    for file in files {
        let mut source = BufReader::with_capacity(CHUNK, Source::open(file, before, ctl)?);
        // An empty file is an entry without data.
        let has_data = !source.fill_buf()?.is_empty();
        archive.push_archive_entry(
            ArchiveEntry::new_file(&file.entry),
            has_data.then_some(source),
        )?;
        before += file.size;
    }
    Ok(archive.finish()?.finish()?)
}

/// A file on its way into the archive. It ends with an error when it is not
/// the file the listing saw, or does not have the size it had then.
struct Source<'a> {
    file: File,
    listed: &'a SourceFile,
    /// The bytes read of this file.
    read: u64,
    /// The bytes of the files before it.
    before: u64,
    ctl: &'a Ctl<'a>,
}

impl<'a> Source<'a> {
    fn open(listed: &'a SourceFile, before: u64, ctl: &'a Ctl) -> io::Result<Source<'a>> {
        let file = File::open(&listed.path).map_err(|error| unreadable(listed, error))?;
        // Of the file that was opened: a link put at its path leads to
        // another one, and nothing of that is read.
        let opened = file.metadata();
        if !opened.is_ok_and(|opened| dirs::file_id(&opened) == listed.id) {
            return Err(changed(listed));
        }
        Ok(Source {
            file,
            listed,
            read: 0,
            before,
            ctl,
        })
    }
}

impl Read for Source<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.ctl.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other(PackError::Stopped));
        }
        let count = self
            .file
            .read(buffer)
            .map_err(|error| unreadable(self.listed, error))?;
        self.read += count as u64;
        let is_short = count == 0 && self.read < self.listed.size;
        if is_short || self.read > self.listed.size {
            return Err(changed(self.listed));
        }
        (self.ctl.progress)(self.before + self.read);
        Ok(count)
    }
}

fn changed(file: &SourceFile) -> io::Error {
    io::Error::other(PackError::Changed(file.path.clone()))
}

fn unreadable(file: &SourceFile, source: io::Error) -> io::Error {
    io::Error::other(PackError::Io {
        path: file.path.clone(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTICLE: u64 = 716_800;

    #[test]
    fn volume_is_64_articles() {
        assert_eq!(volume_size(0, ARTICLE), 45_875_200);
        assert_eq!(volume_size(1, ARTICLE), 45_875_200);
        assert_eq!(volume_size(100 * 45_875_200, ARTICLE), 45_875_200);
    }

    #[test]
    fn volume_doubles_until_the_archive_fits_in_100() {
        assert_eq!(volume_size(100 * 45_875_200 + 1, ARTICLE), 91_750_400);
        for archive in [500 << 30, 100 * 91_750_400, 100 * 91_750_400 + 1] {
            let size = volume_size(archive, ARTICLE);
            assert!(archive.div_ceil(size) <= 100, "{archive}");
            assert!(archive.div_ceil(size / 2) > 100, "{archive}");
        }
    }

    #[test]
    fn bound_counts_whole_blocks() {
        let bound = |size| {
            archive_bound(&[SourceFile {
                path: PathBuf::new(),
                entry: "F/a".into(),
                size,
                id: None,
            }])
        };
        assert_eq!(bound(1), bound(16));
        assert_eq!(bound(17), bound(16) + 16);
        assert_eq!(bound(0), bound(16) - 16);
    }

    #[test]
    fn errors_name_the_file() {
        let path = PathBuf::from("a.mkv");
        let missing = std::io::Error::other("gone");
        let error = PackError::Io {
            path: path.clone(),
            source: missing,
        };
        assert_eq!(error.to_string(), "a.mkv: gone");
        assert_eq!(
            PackError::Changed(path).to_string(),
            "a.mkv: changed while packing"
        );
        assert_eq!(PackError::Stopped.to_string(), "stopped");
        assert_eq!(PackError::Archive("bad".into()).to_string(), "archive: bad");
    }
}
