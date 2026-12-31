//! Downloading a post from the test server by its NZB.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use nzb_rs::Nzb;

use super::nntp::FakeServer;

/// Fetches every segment of an NZB by its ID and writes the files they make
/// into a folder that is there. Gives how many segments the server does not
/// have: their bytes are missing in the files.
pub fn fetch(fake: &FakeServer, nzb: &str, into: &Path) -> usize {
    let nzb = Nzb::parse(nzb).expect("an NZB");
    let mut missing = 0;
    for segment in nzb.files.iter().flat_map(|file| &file.segments) {
        let Some(article) = fake.article(&segment.message_id) else {
            missing += 1;
            continue;
        };
        assert_eq!(article.body.len(), segment.size as usize, "a segment");
        yenc::DecodeOptions::new(into)
            .decode_stream(&article.body[..])
            .expect("a yEnc part");
    }
    missing
}

/// Has `par2 repair` make the fetched files whole. Without the program it
/// does nothing, and `unpack` then does nothing either.
pub fn repair(dir: &Path) {
    if let Some(par2) = super::par2() {
        succeed(Command::new(par2).arg("repair").arg(par2_index(dir)));
    }
}

/// Runs `par2 verify` over the fetched files and unpacks them with `7zz x`.
/// Whether there is something to compare now: not without both programs.
pub fn unpack(dir: &Path, password: &str, into: &Path) -> bool {
    let (Some(par2), Some(seven_zip)) = (super::par2(), super::seven_zip()) else {
        return false;
    };
    succeed(Command::new(par2).arg("verify").arg(par2_index(dir)));
    let first = |name: &str| name.ends_with(".7z") || name.ends_with(".7z.001");
    succeed(
        Command::new(seven_zip)
            .arg("x")
            .arg(format!("-p{password}"))
            .arg(format!("-o{}", into.display()))
            .arg("-y")
            .arg(only_file(dir, first)),
    );
    true
}

/// The recovery file without a recovery slice, which names all the others.
fn par2_index(dir: &Path) -> PathBuf {
    only_file(dir, |name| {
        name.ends_with(".par2") && !name.contains(".vol")
    })
}

fn only_file(dir: &Path, is_it: impl Fn(&str) -> bool) -> PathBuf {
    let entries = fs::read_dir(dir).expect("the fetched files");
    let mut found = entries
        .map(|entry| entry.expect("a fetched file"))
        .filter(|entry| is_it(&entry.file_name().to_string_lossy()));
    let file = found.next().expect("the file to start with").path();
    assert!(found.next().is_none(), "one such file");
    file
}

/// Fails with what the program said.
fn succeed(command: &mut Command) {
    let output = command.output().expect("a program that starts");
    assert!(
        output.status.success(),
        "{command:?}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
