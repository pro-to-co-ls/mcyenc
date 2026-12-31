//! Which recovery files a post gets, and their sizes.

use super::packets;
use crate::names::{par2_name, volume_name};
use crate::types::PostFile;

/// PAR2 has no more: one for each constant of the field (`gf16::constants`).
const MAX_INPUT_SLICES: u64 = 32_768;

#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub slice_size: u64,
    pub input_slices: u32,
    pub recovery_slices: u32,
    pub files: Vec<Recovery>,
}

/// A recovery file.
#[derive(Debug, Clone, PartialEq)]
pub struct Recovery {
    pub name: String,
    /// The exponent of its first recovery slice.
    pub first: u32,
    /// 0 in the index file.
    pub count: u32,
    pub size: u64,
}

/// What `create` writes for the volumes of a post, all of `volume_size` bytes
/// but the last. `percent` is how many recovery slices there are for every 100
/// input slices.
pub fn layout(
    hash: &str,
    volumes: &[PostFile],
    volume_size: u64,
    article_size: u64,
    percent: u8,
) -> Layout {
    let slice_size = slice_size(volumes, article_size);
    with_slices(hash, volumes, volume_size, slice_size, percent)
}

/// Never below what the files of `layout` take for an archive of up to
/// `archive_bound` bytes, in no more volumes than there can be slices.
///
/// A bigger archive can need less: one with slices of twice the size has half
/// the checksums, and every file repeats them. So this is the largest of the
/// sums for the biggest archive of every slice size on the way.
pub fn size_bound(archive_bound: u64, volume_size: u64, article_size: u64, percent: u8) -> u64 {
    // As long as a post's hash.
    let hash = "0".repeat(32);
    let largest = slice_size(&cut(&hash, archive_bound, volume_size), article_size);
    std::iter::successors(Some(article_size.min(largest)), |size| Some(size * 2))
        .take_while(|size| *size <= largest)
        .map(|size| {
            let archive = archive_bound.min(size * MAX_INPUT_SLICES);
            let volumes = cut(&hash, archive, volume_size);
            let layout = with_slices(&hash, &volumes, volume_size, size, percent);
            layout.files.iter().map(|file| file.size).sum()
        })
        .fold(0, u64::max)
}

/// The volumes of an archive.
fn cut(hash: &str, archive: u64, volume_size: u64) -> Vec<PostFile> {
    let total = archive.div_ceil(volume_size) as u32;
    (0..total)
        .map(|at| PostFile {
            name: volume_name(hash, at + 1, total),
            size: volume_size.min(archive - u64::from(at) * volume_size),
        })
        .collect()
}

fn slice_size(volumes: &[PostFile], article_size: u64) -> u64 {
    let archive: u64 = volumes.iter().map(|volume| volume.size).sum();
    if archive < article_size {
        return archive.max(1).next_multiple_of(4);
    }
    // Never fewer than one for each volume, or this would not end. A post has
    // 100 volumes at most, so it does not come to that.
    let most = MAX_INPUT_SLICES.max(volumes.len() as u64);
    let mut size = article_size;
    while input_slices(volumes, size) > most {
        size *= 2;
    }
    size
}

/// A slice holds bytes of one file only.
fn input_slices(volumes: &[PostFile], slice_size: u64) -> u64 {
    volumes
        .iter()
        .map(|volume| volume.size.div_ceil(slice_size))
        .sum()
}

fn with_slices(
    hash: &str,
    volumes: &[PostFile],
    volume_size: u64,
    slice_size: u64,
    percent: u8,
) -> Layout {
    let input_slices = input_slices(volumes, slice_size);
    let recovery_slices = (input_slices * u64::from(percent)).div_ceil(100).max(1);
    let most = (volume_size / slice_size).clamp(1, recovery_slices);
    let mut files = Vec::new();
    let mut first = 0;
    for count in counts(recovery_slices, most) {
        let (at, slices) = (first as u32, count as u32);
        files.push(Recovery {
            name: par2_name(hash, at, slices),
            first: at,
            count: slices,
            size: packets::common_size(volumes, slice_size)
                + count * packets::recovery_size(slice_size),
        });
        first += count;
    }
    Layout {
        slice_size,
        input_slices: input_slices as u32,
        recovery_slices: recovery_slices as u32,
        files,
    }
}

/// How many recovery slices each file holds: none in the index, then 1, 2, 4
/// and so on up to `most`, and the rest in files of `most`.
fn counts(slices: u64, most: u64) -> Vec<u64> {
    let mut counts = vec![0];
    let mut left = slices;
    let mut next = 1;
    while left > 0 {
        let count = next.min(left);
        counts.push(count);
        left -= count;
        next = (next * 2).min(most);
    }
    counts
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef";
    const ARTICLE: u64 = 716_800;
    const VOLUME: u64 = ARTICLE * 64;

    fn total(layout: &Layout) -> u64 {
        layout.files.iter().map(|file| file.size).sum()
    }

    #[test]
    fn archive_is_cut_into_volumes() {
        let volume = |name: &str, size| PostFile {
            name: name.into(),
            size,
        };
        assert_eq!(cut("h", 32, 32), [volume("h.7z", 32)]);
        assert_eq!(
            cut("h", 70, 32),
            [
                volume("h.7z.001", 32),
                volume("h.7z.002", 32),
                volume("h.7z.003", 6),
            ]
        );
    }

    #[test]
    fn full_size() {
        let layout = layout(HASH, &cut(HASH, 100 * VOLUME, VOLUME), VOLUME, ARTICLE, 10);
        assert_eq!(layout.slice_size, ARTICLE);
        assert_eq!(layout.input_slices, 6_400);
        assert_eq!(layout.recovery_slices, 640);
        let counts: Vec<u32> = layout.files.iter().map(|file| file.count).collect();
        assert_eq!(
            counts,
            [0, 1, 2, 4, 8, 16, 32, 64, 64, 64, 64, 64, 64, 64, 64, 64, 1]
        );
        let mut next = 0;
        for file in &layout.files {
            assert_eq!(file.first, next);
            next += file.count;
        }
        assert_eq!(next, 640);
        assert_eq!(layout.files[0].name, format!("{HASH}.par2"));
        assert_eq!(layout.files[3].name, format!("{HASH}.vol003+004.par2"));
    }

    #[test]
    fn small() {
        let one_byte = layout(HASH, &cut(HASH, 1, VOLUME), VOLUME, ARTICLE, 10);
        assert_eq!(one_byte.slice_size, 4);
        assert_eq!(one_byte.input_slices, 1);
        assert_eq!(one_byte.recovery_slices, 1);
        assert_eq!(one_byte.files.len(), 2);
        for (size, slice_size, slices) in [
            (ARTICLE - 1, ARTICLE, 1),
            (ARTICLE, ARTICLE, 1),
            (ARTICLE + 1, ARTICLE, 2),
            (VOLUME, ARTICLE, 64),
            (VOLUME + 1, ARTICLE, 65),
        ] {
            let layout = layout(HASH, &cut(HASH, size, VOLUME), VOLUME, ARTICLE, 10);
            assert_eq!(layout.slice_size, slice_size, "{size}");
            assert_eq!(layout.input_slices, slices, "{size}");
        }
    }

    /// A slice is an article, so a missing article costs one recovery slice,
    /// up to the 32,768 input slices PAR2 has. The slices double where one
    /// more would be too many.
    #[test]
    fn a_slice_is_an_article_up_to_the_most_slices() {
        for (size, slice_size, slices) in [
            (2_001 * ARTICLE, ARTICLE, 2_001),
            (32_768 * ARTICLE, ARTICLE, 32_768),
            (32_768 * ARTICLE + 1, 2 * ARTICLE, 16_385),
        ] {
            let layout = layout(HASH, &cut(HASH, size, VOLUME), VOLUME, ARTICLE, 10);
            assert_eq!(layout.slice_size, slice_size);
            assert_eq!(layout.input_slices, slices);
        }
    }

    /// 10 GiB: a recovery slice for every tenth article of the archive.
    #[test]
    fn a_tenth_of_the_articles() {
        let (archive, volume) = (10 << 30, 4 * VOLUME);
        let volumes = cut(HASH, archive, volume);
        assert_eq!(volumes.len(), 59);
        let layout = layout(HASH, &volumes, volume, ARTICLE, 10);
        assert_eq!(layout.slice_size, ARTICLE);
        assert_eq!(layout.input_slices, 14_980);
        assert_eq!(layout.recovery_slices, 1_498);
    }

    /// 32,768 slices with their checksums in 519 files need more than the
    /// 16,385 slices of twice the size that one more byte leads to.
    #[test]
    fn bound_covers_smaller_archives() {
        let (article, volume) = (100_000, 6_400_000);
        let archive = 32_768 * article;
        let files = |size| layout(HASH, &cut(HASH, size, volume), volume, article, 100);
        let (smaller, bigger) = (files(archive), files(archive + 1));
        assert_eq!(smaller.files.len(), 519);
        assert!(total(&smaller) > total(&bigger));
        let bound = size_bound(archive + 1, volume, article, 100);
        assert_eq!(bound, total(&smaller));
    }

    /// A slice holds bytes of one volume only, so there are never fewer slices
    /// than volumes. PAR2 has no set of that many, and no post that many
    /// volumes: this only shows that the slices stop growing.
    #[test]
    fn more_volumes_than_slices_allowed() {
        for size in [ARTICLE, 3 * ARTICLE] {
            let volumes = cut(HASH, 32_769 * size, size);
            let layout = layout(HASH, &volumes, size, ARTICLE, 10);
            assert_eq!(layout.input_slices, 32_769);
            assert!(layout.slice_size >= size);
        }
    }

    #[test]
    fn bound_is_no_more_than_needed() {
        let archive = 100 * VOLUME;
        let layout = layout(HASH, &cut(HASH, archive, VOLUME), VOLUME, ARTICLE, 10);
        let bound = size_bound(archive, VOLUME, ARTICLE, 10);
        assert_eq!(bound, total(&layout));
    }

    proptest! {
        #[test]
        fn bound_is_never_below(
            bound in 1_u64..2_000_000,
            part in 0.0..=1.0_f64,
            article in 1_u64..40,
            percent in 1_u8..=100,
        ) {
            let article = article * 4;
            let mut volume_size = article * 64;
            while bound.div_ceil(volume_size) > 100 {
                volume_size *= 2;
            }
            let size = ((bound as f64 * part) as u64).clamp(1, bound);
            let layout = layout(HASH, &cut(HASH, size, volume_size), volume_size, article, percent);
            prop_assert!(layout.input_slices <= 32_768);
            prop_assert!(size_bound(bound, volume_size, article, percent) >= total(&layout));
        }
    }
}
