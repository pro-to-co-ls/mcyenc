//! What a post needs before it starts.

use crate::types::{PostFile, SourceFile};
use crate::{pack, par2, yenc};

/// What is left free in the staging folder beside a post.
pub const MARGIN: u64 = 64 << 20;

/// The free space the staging folder must have for a post of `files`: its
/// archive, its recovery files and the margin.
pub fn staging_needed(
    files: &[SourceFile],
    volume_size: u64,
    article_size: u64,
    percent: u8,
) -> u64 {
    let archive = pack::archive_bound(files);
    archive + par2::size_bound(archive, volume_size, article_size, percent) + MARGIN
}

/// How many articles the files of a post take.
pub fn articles(files: &[PostFile], article_size: u64) -> u64 {
    let parts = files
        .iter()
        .map(|file| yenc::parts(file.size, article_size));
    parts.map(u64::from).sum()
}
