//! Writes the recovery files.
//!
//! The volumes are read twice. The first time gives the checksums, and with
//! them the packets every file starts with. The second time the recovery
//! slices are computed, one range of bytes after the other when all of them
//! do not fit into the memory allowed.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use md5::{Digest, Md5};
use rayon::prelude::*;

use super::gf16;
use super::packets::{self, FileSums, RecoveryPacket};
use super::{Layout, Recovery};
use crate::dirs::create_private_file;
use crate::types::PostFile;

/// How a caller steers `create`.
pub struct Ctl<'a> {
    pub stop: &'a AtomicBool,
    /// Called with the bytes read so far and the bytes to read, which are
    /// `progress_total`.
    pub progress: &'a (dyn Fn(u64, u64) + Sync),
    /// How many bytes of recovery slices are held at once. What is read of the
    /// volumes, 32 MiB or one range of a slice, comes on top, and so do its
    /// factors: 2 bytes for every recovery slice and input slice read.
    pub memory: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum Par2Error {
    #[error("recovery files: {0}")]
    Io(#[from] io::Error),
    #[error("stopped")]
    Stopped,
}

/// How much of a volume is read at once for its checksums.
const CHUNK: u64 = 1 << 20;

/// How much of the volumes is held at once while the slices are computed, if
/// `Ctl::memory` is not less.
const INPUT: usize = 32 << 20;

/// How much of a recovery slice is computed at once. It stays in the first
/// cache of a core while the same block of many input slices is added.
const BLOCK: usize = 32 << 10;

/// Writes the files of `layout` into `dir`, where the volumes are.
///
/// Each is written under a temporary name and renamed when all are whole. A
/// run that ends early leaves the temporary files, and the next one writes
/// over them.
pub fn create(
    dir: &Path,
    volumes: &[PostFile],
    layout: &Layout,
    ctl: &Ctl,
) -> Result<(), Par2Error> {
    let progress = Progress {
        ctl,
        done: Mutex::new(0),
        of: progress_total(volumes),
    };
    let mut files = volumes
        .par_iter()
        .map(|volume| checksums(dir, volume, layout.slice_size, &progress))
        .collect::<Result<Vec<_>, _>>()?;
    files.sort_by_key(FileSums::order);
    let (set, common) = packets::common(layout.slice_size, &files);

    let mut outputs = Vec::new();
    for file in &layout.files {
        let path = unfinished(dir, file);
        let written = create_private_file(&path).and_then(|mut file| file.write_all(&common));
        named(&path, written)?;
        outputs.extend((0..file.count).map(|n| Output {
            path: path.clone(),
            at: common.len() as u64 + u64::from(n) * packets::recovery_size(layout.slice_size),
            packet: RecoveryPacket::new(set, file.first + n),
        }));
    }
    let inputs = inputs(dir, &files, layout.slice_size);
    compute(&inputs, &mut outputs, layout.slice_size, &progress)?;
    for output in outputs {
        let head = output.packet.head(layout.slice_size);
        write_at(&output.path, output.at, [head.as_slice()])?;
    }

    // On the disk before they get their names, so a file that has its name
    // after a power cut is whole.
    for file in &layout.files {
        let path = unfinished(dir, file);
        let written = File::options().write(true).open(&path);
        named(&path, written.and_then(|file| file.sync_all()))?;
    }
    for file in &layout.files {
        let path = dir.join(&file.name);
        named(&path, fs::rename(unfinished(dir, file), &path))?;
    }
    Ok(())
}

/// The number `Ctl::progress` has reached when `create` is done: the bytes of
/// the volumes, each read twice.
pub fn progress_total(volumes: &[PostFile]) -> u64 {
    2 * volumes.iter().map(|volume| volume.size).sum::<u64>()
}

/// Whether every file of `layout` is in `dir` with its size.
pub fn complete(dir: &Path, layout: &Layout) -> bool {
    layout.files.iter().all(|file| {
        fs::metadata(dir.join(&file.name)).is_ok_and(|on_disk| on_disk.len() == file.size)
    })
}

fn unfinished(dir: &Path, file: &Recovery) -> PathBuf {
    dir.join(format!("{}.tmp", file.name))
}

/// Puts the path in front of what the system says about it.
fn named<T>(path: &Path, result: io::Result<T>) -> Result<T, Par2Error> {
    let error = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
    Ok(result.map_err(error)?)
}

struct Progress<'a> {
    ctl: &'a Ctl<'a>,
    done: Mutex<u64>,
    of: u64,
}

impl Progress<'_> {
    /// Counts `bytes` as read, unless the run is to stop.
    fn add(&self, bytes: u64) -> Result<(), Par2Error> {
        if self.ctl.stop.load(Ordering::Relaxed) {
            return Err(Par2Error::Stopped);
        }
        // Held during the call, so that the numbers only ever rise.
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        *done += bytes;
        (self.ctl.progress)(*done, self.of);
        Ok(())
    }
}

/// Cuts `total` into pieces of `size` and a last smaller one.
fn pieces(total: u64, size: u64) -> impl Iterator<Item = u64> {
    (0..total)
        .step_by(size as usize)
        .map(move |at| size.min(total - at))
}

fn checksums(
    dir: &Path,
    volume: &PostFile,
    slice_size: u64,
    progress: &Progress,
) -> Result<FileSums, Par2Error> {
    let path = dir.join(&volume.name);
    let mut file = named(&path, File::open(&path))?;
    let size = named(&path, file.metadata())?.len();
    if size != volume.size {
        let what = format!("{}: {size} bytes, not {}", path.display(), volume.size);
        return Err(io::Error::new(ErrorKind::InvalidData, what).into());
    }
    let mut start = Vec::new();
    named(&path, (&file).take(packets::START).read_to_end(&mut start))?;
    named(&path, file.rewind())?;

    let mut whole = Md5::new();
    let mut slices = Vec::new();
    let mut buffer = vec![0; CHUNK as usize];
    let zeros = vec![0; CHUNK as usize];
    for slice in pieces(size, slice_size) {
        let (mut md5, mut crc) = (Md5::new(), crc32fast::Hasher::new());
        for len in pieces(slice, CHUNK) {
            let bytes = &mut buffer[..len as usize];
            named(&path, file.read_exact(bytes))?;
            whole.update(&bytes);
            md5.update(&bytes);
            crc.update(bytes);
            progress.add(len)?;
        }
        for len in pieces(slice_size - slice, CHUNK) {
            md5.update(&zeros[..len as usize]);
            crc.update(&zeros[..len as usize]);
        }
        slices.push((md5.finalize().into(), crc.finalize()));
    }
    Ok(FileSums {
        name: volume.name.clone(),
        size,
        md5: whole.finalize().into(),
        start: Md5::digest(start).into(),
        slices,
    })
}

/// A slice of a volume.
struct Input {
    path: PathBuf,
    at: u64,
    /// Less than a slice at the end of a volume. The rest counts as zeros.
    size: u64,
}

impl Input {
    /// Reads the bytes from `start` on. Gives how many of them the volume has.
    fn read(&self, start: u64, bytes: &mut [u8]) -> Result<u64, Par2Error> {
        let len = (bytes.len() as u64).min(self.size.saturating_sub(start));
        let (bytes, zeros) = bytes.split_at_mut(len as usize);
        zeros.fill(0);
        let read = |mut file: File| {
            file.seek(SeekFrom::Start(self.at + start))?;
            file.read_exact(bytes)
        };
        named(&self.path, File::open(&self.path).and_then(read))?;
        Ok(len)
    }
}

/// The slices of all volumes in the order they are numbered in.
fn inputs(dir: &Path, files: &[FileSums], slice_size: u64) -> Vec<Input> {
    let mut inputs = Vec::new();
    for file in files {
        let mut at = 0;
        for size in pieces(file.size, slice_size) {
            inputs.push(Input {
                path: dir.join(&file.name),
                at,
                size,
            });
            at += size;
        }
    }
    inputs
}

/// A recovery slice.
struct Output {
    path: PathBuf,
    /// Where its packet starts in the file.
    at: u64,
    packet: RecoveryPacket,
}

/// Computes the recovery slices and writes them behind the heads of their
/// packets.
fn compute(
    inputs: &[Input],
    outputs: &mut [Output],
    slice_size: u64,
    progress: &Progress,
) -> Result<(), Par2Error> {
    let constants: Vec<u16> = gf16::constants().take(inputs.len()).collect();
    let slice_size = slice_size as usize;
    let range = (progress.ctl.memory / outputs.len() / 2 * 2).clamp(2, slice_size);
    let batch = (INPUT.min(progress.ctl.memory) / range)
        .min(inputs.len())
        .max(1);
    let rows = outputs.len();
    let mut sums = vec![0; range * rows];
    let mut bytes = vec![0; range * batch];
    for start in (0..slice_size).step_by(range) {
        let len = range.min(slice_size - start);
        let sums = &mut sums[..len * rows];
        sums.fill(0);
        for (inputs, constants) in inputs.chunks(batch).zip(constants.chunks(batch)) {
            let bytes = &mut bytes[..len * inputs.len()];
            let read: Result<u64, Par2Error> = bytes
                .par_chunks_exact_mut(len)
                .zip(inputs)
                .map(|(bytes, input)| input.read(start as u64, bytes))
                .sum();
            let read = read?;
            add_products(sums, bytes, len, &factors(constants, rows));
            progress.add(read)?;
        }
        write_range(outputs, sums, start as u64)?;
    }
    Ok(())
}

/// Writes the bytes of the recovery slices from `start` on.
fn write_range(outputs: &mut [Output], sums: &[u8], start: u64) -> Result<(), Par2Error> {
    let rows = outputs.len();
    let outputs = outputs.par_iter_mut().enumerate();
    outputs.try_for_each(|(row, output)| {
        let blocks = blocks(sums, row, rows);
        blocks.clone().for_each(|block| output.packet.update(block));
        let body = output.at + packets::RECOVERY_HEAD;
        write_at(&output.path, body + start, blocks)
    })
}

/// For each recovery slice the factor of the input slices with these
/// constants: the constant to the power of the recovery slice's exponent.
///
/// For the input slices in memory only: with the most slices there are, the
/// factors of all of them would take more memory than the slices.
fn factors(constants: &[u16], outputs: usize) -> Vec<Vec<u16>> {
    let next = |row: &Vec<u16>| {
        let factors = row.iter().zip(constants);
        Some(factors.map(|(a, b)| gf16::mul(*a, *b)).collect())
    };
    std::iter::successors(Some(vec![1; constants.len()]), next)
        .take(outputs)
        .collect()
}

/// Adds the input slices, times their factors, to the recovery slices. `len`
/// bytes of each are there.
///
/// `sums` holds the first block of every recovery slice, then the second of
/// every one, and so on. A core then takes one block of all slices at a time,
/// and reads that block of the input slices from memory once.
fn add_products(sums: &mut [u8], inputs: &[u8], len: usize, factors: &[Vec<u16>]) {
    let rows = factors.len();
    let columns = sums.par_chunks_mut(BLOCK * rows).enumerate();
    columns.for_each(|(column, sums)| {
        let width = sums.len() / rows;
        let sums = sums.par_chunks_exact_mut(width).zip(factors);
        sums.for_each(|(sum, factors)| {
            for (input, factor) in inputs.chunks_exact(len).zip(factors) {
                gf16::mul_add(sum, &input[column * BLOCK..][..width], *factor);
            }
        });
    });
}

/// The blocks of recovery slice number `row`.
fn blocks(sums: &[u8], row: usize, rows: usize) -> impl Iterator<Item = &[u8]> + Clone {
    sums.chunks(BLOCK * rows).map(move |sums| {
        let width = sums.len() / rows;
        &sums[row * width..][..width]
    })
}

fn write_at<'a>(
    path: &Path,
    at: u64,
    parts: impl IntoIterator<Item = &'a [u8]>,
) -> Result<(), Par2Error> {
    let write = |mut file: File| {
        file.seek(SeekFrom::Start(at))?;
        parts.into_iter().try_for_each(|part| file.write_all(part))
    };
    named(path, File::options().write(true).open(path).and_then(write))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The factors of some input slices are theirs in the table of all.
    #[test]
    fn factors_of_some_slices() {
        let constants: Vec<u16> = gf16::constants().take(6).collect();
        let all = factors(&constants, 4);
        assert_eq!(all[0], [1; 6]);
        assert_eq!(all[1], constants);
        assert_eq!(all[3][5], gf16::mul(all[2][5], constants[5]));
        let some = factors(&constants[2..5], 4);
        assert_eq!(some.len(), 4);
        for (some, all) in some.iter().zip(&all) {
            assert_eq!(some, &all[2..5]);
        }
    }
}
