//! One stream of bytes over several volume files.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::dirs::create_private_file;
use crate::names::volume_name;
use crate::types::PostFile;

/// The archive writer hands over 16 bytes at a time.
const BUFFER: usize = 1 << 20;

/// Writes `<hash>.7z.001`, `.002` and so on, each full before the next one
/// starts. One of them is open at a time.
pub struct SplitWriter {
    dir: PathBuf,
    hash: String,
    volume_size: u64,
    /// Where the next byte goes, counted from the start of volume 1.
    position: u64,
    /// The bytes of all volumes together.
    len: u64,
    /// The volume at `position`, unless `room` is 0.
    current: BufWriter<File>,
    /// The bytes `current` still takes before the next volume has to be
    /// opened.
    room: u64,
}

impl SplitWriter {
    /// Creates the first volume in `dir`.
    pub fn create(dir: &Path, hash: &str, volume_size: u64) -> io::Result<SplitWriter> {
        let first = create_private_file(&volume_path(dir, hash, 0))?;
        Ok(SplitWriter {
            dir: dir.to_owned(),
            hash: hash.to_owned(),
            volume_size,
            position: 0,
            len: 0,
            current: BufWriter::with_capacity(BUFFER, first),
            room: volume_size,
        })
    }

    /// The volumes, in order, all of them on the disk and not only in the
    /// system's cache: a restart goes on posting from every volume that has
    /// its size. A single one loses its number.
    pub fn finish(mut self) -> io::Result<Vec<PostFile>> {
        self.current.flush()?;
        // Closed first: not every system renames an open file.
        drop(self.current);
        let total = self.len.div_ceil(self.volume_size).max(1) as u32;
        for index in 0..total {
            let path = volume_path(&self.dir, &self.hash, index.into());
            // Windows syncs only what is open for writing.
            OpenOptions::new().write(true).open(path)?.sync_all()?;
        }
        if total == 1 {
            fs::rename(
                volume_path(&self.dir, &self.hash, 0),
                self.dir.join(volume_name(&self.hash, 1, 1)),
            )?;
        }
        let volume = |index: u32| PostFile {
            name: volume_name(&self.hash, index + 1, total),
            size: (self.len - u64::from(index) * self.volume_size).min(self.volume_size),
        };
        Ok((0..total).map(volume).collect())
    }

    /// Opens the volume at `position`.
    fn enter(&mut self) -> io::Result<()> {
        self.current.flush()?;
        let index = self.position / self.volume_size;
        let offset = self.position % self.volume_size;
        // The volumes a seek jumped over are full as well, of zeros.
        for skipped in self.len / self.volume_size..index {
            self.open(skipped)?.set_len(self.volume_size)?;
        }
        let mut file = self.open(index)?;
        file.seek(SeekFrom::Start(offset))?;
        self.current = BufWriter::with_capacity(BUFFER, file);
        self.room = self.volume_size - offset;
        Ok(())
    }

    /// A volume that was not written to yet starts empty, whatever an earlier
    /// try left under its name.
    fn open(&self, index: u64) -> io::Result<File> {
        let path = volume_path(&self.dir, &self.hash, index);
        if index >= self.len.div_ceil(self.volume_size) {
            create_private_file(&path)
        } else {
            OpenOptions::new().write(true).open(path)
        }
    }
}

/// How many volumes there will be is not known while they are written: each
/// has a number.
fn volume_path(dir: &Path, hash: &str, index: u64) -> PathBuf {
    dir.join(volume_name(hash, index as u32 + 1, u32::MAX))
}

impl Write for SplitWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // Nothing to write opens no volume.
        if data.is_empty() {
            return Ok(0);
        }
        if self.room == 0 {
            self.enter()?;
        }
        let fits = self.room.min(data.len() as u64) as usize;
        let written = self.current.write(&data[..fits])?;
        self.position += written as u64;
        self.room -= written as u64;
        self.len = self.len.max(self.position);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.current.flush()
    }
}

impl Seek for SplitWriter {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.len.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        };
        let target = target.ok_or(ErrorKind::InvalidInput)?;
        // The archive writer asks for its position at every file: that keeps
        // the volume open.
        if target != self.position {
            self.position = target;
            self.room = 0;
        }
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::ErrorKind;
    use tempfile::TempDir;

    /// A writer of volumes of 100 bytes, and their folder.
    fn volumes_of_100() -> (TempDir, SplitWriter) {
        let dir = tempfile::tempdir().unwrap();
        let writer = SplitWriter::create(dir.path(), "h", 100).unwrap();
        (dir, writer)
    }

    fn read(dir: &TempDir, name: &str) -> Vec<u8> {
        fs::read(dir.path().join(name)).unwrap()
    }

    /// The names in the folder, sorted.
    fn listing(dir: &TempDir) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn volume(name: &str, size: u64) -> PostFile {
        PostFile {
            name: name.into(),
            size,
        }
    }

    /// 250 bytes, no two neighbours alike.
    fn counting() -> Vec<u8> {
        (0..250).collect()
    }

    #[test]
    fn three_volumes() {
        let (dir, mut writer) = volumes_of_100();
        // Pieces that end inside a volume, across a boundary and on one.
        for piece in [0..30, 30..130, 130..200, 200..250] {
            writer.write_all(&counting()[piece]).unwrap();
        }
        let files = writer.finish().unwrap();
        assert_eq!(
            files,
            [
                volume("h.7z.001", 100),
                volume("h.7z.002", 100),
                volume("h.7z.003", 50)
            ]
        );
        assert_eq!(listing(&dir), ["h.7z.001", "h.7z.002", "h.7z.003"]);
        assert_eq!(read(&dir, "h.7z.001"), counting()[..100]);
        assert_eq!(read(&dir, "h.7z.002"), counting()[100..200]);
        assert_eq!(read(&dir, "h.7z.003"), counting()[200..]);
    }

    #[test]
    fn full_volumes_leave_no_empty_one() {
        let (dir, mut writer) = volumes_of_100();
        writer.write_all(&counting()[..200]).unwrap();
        assert_eq!(writer.write(&[]).unwrap(), 0);
        let files = writer.finish().unwrap();
        assert_eq!(files, [volume("h.7z.001", 100), volume("h.7z.002", 100)]);
        assert_eq!(listing(&dir), ["h.7z.001", "h.7z.002"]);
    }

    #[test]
    fn one_volume_has_no_number() {
        for size in [0, 1, 99, 100] {
            let (dir, mut writer) = volumes_of_100();
            writer.write_all(&counting()[..size]).unwrap();
            let files = writer.finish().unwrap();
            assert_eq!(files, [volume("h.7z", size as u64)]);
            assert_eq!(listing(&dir), ["h.7z"]);
            assert_eq!(read(&dir, "h.7z"), counting()[..size]);
        }
    }

    #[test]
    fn overwriting_the_start_changes_volume_1_alone() {
        let (dir, mut writer) = volumes_of_100();
        writer.write_all(&counting()).unwrap();
        assert_eq!(writer.seek(SeekFrom::Start(0)).unwrap(), 0);
        writer.write_all(&[255; 32]).unwrap();
        let files = writer.finish().unwrap();
        assert_eq!(files.iter().map(|file| file.size).sum::<u64>(), 250);
        let first = read(&dir, "h.7z.001");
        assert_eq!(first[..32], [255; 32]);
        assert_eq!(first[32..], counting()[32..100]);
        assert_eq!(read(&dir, "h.7z.002"), counting()[100..200]);
        assert_eq!(read(&dir, "h.7z.003"), counting()[200..]);
    }

    #[test]
    fn a_gap_is_zeros() {
        let (dir, mut writer) = volumes_of_100();
        writer.write_all(&[1; 40]).unwrap();
        // Over the rest of volume 1, all of volume 2 and the start of 3.
        writer.seek(SeekFrom::Start(230)).unwrap();
        writer.write_all(&[2; 5]).unwrap();
        let files = writer.finish().unwrap();
        assert_eq!(files[2], volume("h.7z.003", 35));
        let first = read(&dir, "h.7z.001");
        assert_eq!(first[..40], [1; 40]);
        assert_eq!(first[40..], [0; 60]);
        assert_eq!(read(&dir, "h.7z.002"), [0; 100]);
        let third = read(&dir, "h.7z.003");
        assert_eq!(third[..30], [0; 30]);
        assert_eq!(third[30..], [2; 5]);
    }

    #[test]
    fn a_gap_after_going_back_is_zeros() {
        let (dir, mut writer) = volumes_of_100();
        writer.write_all(&[1; 140]).unwrap();
        writer.seek(SeekFrom::Start(0)).unwrap();
        writer.write_all(&[2; 10]).unwrap();
        writer.seek(SeekFrom::Start(200)).unwrap();
        writer.write_all(&[3; 10]).unwrap();
        writer.finish().unwrap();
        assert_eq!(read(&dir, "h.7z.001"), [vec![2; 10], vec![1; 90]].concat());
        assert_eq!(read(&dir, "h.7z.002"), [vec![1; 40], vec![0; 60]].concat());
        assert_eq!(read(&dir, "h.7z.003"), [3; 10]);
    }

    /// The first one, one that a seek jumped over, and the last.
    #[cfg(unix)]
    #[test]
    fn volumes_are_for_the_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, mut writer) = volumes_of_100();
        writer.write_all(&[1; 40]).unwrap();
        writer.seek(SeekFrom::Start(230)).unwrap();
        writer.write_all(&[2; 5]).unwrap();
        for file in writer.finish().unwrap() {
            let found = fs::metadata(dir.path().join(&file.name)).unwrap();
            assert_eq!(found.permissions().mode() & 0o777, 0o600, "{}", file.name);
        }
    }

    #[test]
    fn seeking() {
        let (_dir, mut writer) = volumes_of_100();
        writer.write_all(&counting()).unwrap();
        assert_eq!(writer.stream_position().unwrap(), 250);
        assert_eq!(writer.seek(SeekFrom::End(-60)).unwrap(), 190);
        assert_eq!(writer.seek(SeekFrom::Current(-20)).unwrap(), 170);
        assert_eq!(writer.seek(SeekFrom::Current(5)).unwrap(), 175);
        for before_the_start in [SeekFrom::Current(-176), SeekFrom::End(-251)] {
            let error = writer.seek(before_the_start).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput);
        }
        // A refused seek leaves the writer where it was.
        assert_eq!(writer.stream_position().unwrap(), 175);
    }

    #[test]
    fn flushed_bytes_are_in_the_file() {
        let (dir, mut writer) = volumes_of_100();
        writer.write_all(&counting()[..10]).unwrap();
        writer.flush().unwrap();
        assert_eq!(read(&dir, "h.7z.001"), counting()[..10]);
    }

    #[test]
    fn what_an_earlier_try_left_is_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["h.7z.001", "h.7z.002"] {
            fs::write(dir.path().join(name), [9; 100]).unwrap();
        }
        let mut writer = SplitWriter::create(dir.path(), "h", 100).unwrap();
        writer.write_all(&counting()[..110]).unwrap();
        writer.finish().unwrap();
        assert_eq!(read(&dir, "h.7z.001"), counting()[..100]);
        assert_eq!(read(&dir, "h.7z.002"), counting()[100..110]);
    }

    #[test]
    fn a_folder_that_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        assert!(SplitWriter::create(&gone, "h", 100).is_err());
    }

    #[test]
    fn a_volume_that_cannot_be_created() {
        let (dir, mut writer) = volumes_of_100();
        // A folder where the second volume goes.
        fs::create_dir(dir.path().join("h.7z.002")).unwrap();
        writer.write_all(&counting()[..100]).unwrap();
        assert!(writer.write_all(&[1]).is_err());
    }

    /// `finish` opens every volume again to sync it, and passes on what fails.
    #[test]
    fn a_volume_that_cannot_be_synced() {
        for name in ["h.7z.001", "h.7z.002", "h.7z.003"] {
            let (dir, mut writer) = volumes_of_100();
            writer.write_all(&counting()).unwrap();
            fs::remove_file(dir.path().join(name)).unwrap();
            assert!(writer.finish().is_err(), "{name}");
        }
    }

    #[test]
    fn a_volume_that_cannot_be_renamed() {
        let (dir, writer) = volumes_of_100();
        fs::create_dir(dir.path().join("h.7z")).unwrap();
        assert!(writer.finish().is_err());
    }
}
