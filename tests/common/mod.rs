//! What the integration tests share.
#![allow(dead_code)]

pub mod download;
pub mod nntp;
pub mod socks;

use std::path::{Path, PathBuf};

/// The first of `names` on PATH. Without one the test skips, naming the
/// package to install; with MCYENC_TEST_STRICT set that is a failure, so a
/// coverage run cannot pass over a suite that skipped itself.
pub fn tool(names: &[&str], package: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        for name in names {
            for file in [dir.join(name), dir.join(format!("{name}.exe"))] {
                if file.is_file() {
                    return Some(file);
                }
            }
        }
    }
    let hint = format!("skipped: install {package}");
    assert!(std::env::var_os("MCYENC_TEST_STRICT").is_none(), "{hint}");
    eprintln!("{hint}");
    None
}

/// The path of a folder with the names the disk has for them. Windows can
/// hand out a temporary folder under a short name (`RUNNER~1`), and a typed
/// folder is spelled out like any other name.
pub fn on_disk(folder: &Path) -> PathBuf {
    let disk = std::fs::canonicalize(folder).expect("a folder that is there");
    let text = disk.to_str().expect("a path in Unicode");
    // Windows answers `\\?\C:\...`.
    PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text))
}

/// 7-Zip, to open what `pack` wrote.
pub fn seven_zip() -> Option<PathBuf> {
    tool(&["7zz", "7z"], "7zip")
}

/// par2cmdline, to verify and repair with what `par2` wrote.
pub fn par2() -> Option<PathBuf> {
    tool(&["par2"], "par2")
}
