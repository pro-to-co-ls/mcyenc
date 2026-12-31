//! Finding the folders to upload.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::dirs;
use crate::types::SourceFile;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    /// A symbolic link or a special file.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: OsString,
    pub kind: Kind,
}

pub trait Fs {
    /// What a folder holds, in any order. Symbolic links are `Other`.
    fn list(&self, dir: &Path) -> io::Result<Vec<Entry>>;
}

pub struct RealFs;

impl Fs for RealFs {
    fn list(&self, dir: &Path) -> io::Result<Vec<Entry>> {
        std::fs::read_dir(dir)?
            .map(|entry| {
                let entry = entry?;
                // Of the entry itself: a link is not followed.
                let found = entry.file_type()?;
                let kind = if found.is_dir() {
                    Kind::Dir
                } else if found.is_file() {
                    Kind::File
                } else {
                    Kind::Other
                };
                Ok(Entry {
                    name: entry.file_name(),
                    kind,
                })
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    Post(PathBuf),
    /// Uploaded before.
    Done(PathBuf),
    Failed {
        path: PathBuf,
        reason: String,
    },
}

/// The posts below a folder, depth first in name order, one at a time.
pub struct Walk<F: Fs> {
    fs: F,
    skip: Vec<PathBuf>,
    done: Arc<HashSet<PathBuf>>,
    /// The folders still to look at, one list per level.
    levels: Vec<std::vec::IntoIter<PathBuf>>,
}

impl<F: Fs> Walk<F> {
    pub fn new(fs: F, parent: PathBuf, skip: Vec<PathBuf>, done: Arc<HashSet<PathBuf>>) -> Walk<F> {
        Walk {
            fs,
            skip,
            done,
            levels: vec![vec![parent].into_iter()],
        }
    }
}

impl<F: Fs> Iterator for Walk<F> {
    type Item = Found;

    fn next(&mut self) -> Option<Found> {
        loop {
            let Some(dir) = self.levels.last_mut()?.next() else {
                self.levels.pop();
                continue;
            };
            if self.skip.contains(&dir) {
                continue;
            }
            if self.done.contains(&dir) {
                return Some(Found::Done(dir));
            }
            let entries = match self.fs.list(&dir) {
                Ok(entries) => entries,
                Err(error) => {
                    return Some(Found::Failed {
                        path: dir,
                        reason: error.to_string(),
                    });
                }
            };
            let mut below = Vec::new();
            let mut has_file = false;
            for Entry { name, kind } in entries {
                let text = name.to_string_lossy();
                match kind {
                    Kind::File => has_file |= !is_junk(&text),
                    Kind::Dir if !text.starts_with('.') => below.push(name),
                    Kind::Dir | Kind::Other => {}
                }
            }
            if has_file {
                return Some(Found::Post(dir));
            }
            below.sort();
            let below: Vec<PathBuf> = below.into_iter().map(|name| dir.join(name)).collect();
            self.levels.push(below.into_iter());
        }
    }
}

/// Whether a file is left by a file manager: it is neither counted nor packed.
pub fn is_junk(name: &str) -> bool {
    matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini") || name.starts_with("._")
}

/// The files of one post.
#[derive(Debug)]
pub struct Listing {
    pub name: String,
    pub files: Vec<SourceFile>,
    pub bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum WalkError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{}: name is not Unicode", .0.display())]
    NotUnicode(PathBuf),
    #[error("{}: no files", .0.display())]
    Empty(PathBuf),
}

fn unicode<'a>(name: &'a OsStr, path: &Path) -> Result<&'a str, WalkError> {
    name.to_str()
        .ok_or_else(|| WalkError::NotUnicode(path.to_path_buf()))
}

/// A folder's name. The root of a drive has none.
fn folder_name(folder: &Path) -> &OsStr {
    folder.file_name().unwrap_or(OsStr::new("root"))
}

/// Everything below `post` that is packed, sorted by its name in the archive.
pub fn list(post: &Path) -> Result<Listing, WalkError> {
    // The whole path is written to the path list.
    unicode(post.as_os_str(), post)?;
    let name = unicode(folder_name(post), post)?.to_string();
    let mut files = Vec::new();
    let mut folders = vec![(post.to_path_buf(), name.clone())];
    while let Some((folder, prefix)) = folders.pop() {
        let failed = |path: &Path, source| WalkError::Io {
            path: path.to_path_buf(),
            source,
        };
        let entries = RealFs
            .list(&folder)
            .map_err(|source| failed(&folder, source))?;
        for found in entries {
            let path = folder.join(&found.name);
            let text = found.name.to_string_lossy();
            match found.kind {
                Kind::Dir => {
                    let entry = format!("{prefix}/{}", unicode(&found.name, &path)?);
                    folders.push((path, entry));
                }
                Kind::File if !is_junk(&text) => {
                    let entry = format!("{prefix}/{}", unicode(&found.name, &path)?);
                    let found =
                        std::fs::symlink_metadata(&path).map_err(|source| failed(&path, source))?;
                    let (size, id) = (found.len(), dirs::file_id(&found));
                    files.push(SourceFile {
                        path,
                        entry,
                        size,
                        id,
                    });
                }
                Kind::File | Kind::Other => {}
            }
        }
    }
    if files.is_empty() {
        return Err(WalkError::Empty(post.to_path_buf()));
    }
    files.sort_by(|a, b| a.entry.cmp(&b.entry));
    Ok(Listing {
        name,
        bytes: files.iter().map(|file| file.size).sum(),
        files,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use super::*;

    /// Listings made up for a test, and the folders that were asked for.
    #[derive(Default)]
    struct Fake {
        folders: HashMap<PathBuf, Vec<Entry>>,
        listed: RefCell<Vec<PathBuf>>,
    }

    impl Fake {
        /// Folders end in `/`, symlinks in `@`, the rest are files.
        fn with(mut self, folder: &str, names: &[&str]) -> Fake {
            let entries = names.iter().map(|name| entry(name)).collect();
            self.folders.insert(folder.into(), entries);
            self
        }

        fn listed(&self) -> Vec<PathBuf> {
            self.listed.borrow().clone()
        }
    }

    fn entry(name: &str) -> Entry {
        let kind = match name.chars().last() {
            Some('/') => Kind::Dir,
            Some('@') => Kind::Other,
            _ => Kind::File,
        };
        Entry {
            name: name.trim_end_matches(['/', '@']).into(),
            kind,
        }
    }

    impl Fs for &Fake {
        fn list(&self, dir: &Path) -> io::Result<Vec<Entry>> {
            self.listed.borrow_mut().push(dir.to_path_buf());
            self.folders
                .get(dir)
                .cloned()
                .ok_or_else(|| io::Error::other("no such folder"))
        }
    }

    fn walk<'a>(fake: &'a Fake, skip: &[&str], done: &[&str]) -> Walk<&'a Fake> {
        let done = done.iter().map(PathBuf::from).collect();
        Walk::new(
            fake,
            "p".into(),
            skip.iter().map(PathBuf::from).collect(),
            Arc::new(done),
        )
    }

    fn posts(paths: &[&str]) -> Vec<Found> {
        paths.iter().map(|path| Found::Post(path.into())).collect()
    }

    /// A tree of posts, with what must not become a post around it.
    fn tree() -> Fake {
        Fake::default()
            .with(
                "p",
                &[
                    "Show/",
                    "Movie B/",
                    "Movie A/",
                    ".hidden/",
                    "out/",
                    "link@",
                    ".DS_Store",
                    "Thumbs.db",
                    "Junk/",
                ],
            )
            .with("p/Movie A", &["movie.mkv"])
            .with("p/Movie B", &["Subs/", "movie.mkv"])
            .with("p/Show", &["Season 2/", "Season 1/", "desktop.ini"])
            .with("p/Show/Season 1", &["e01.mkv"])
            .with("p/Show/Season 2", &["e01.mkv"])
            .with("p/Junk", &["._x", ".DS_Store", "link@"])
            .with("p/.hidden", &["x"])
            .with("p/out", &["x.nzb"])
    }

    #[test]
    fn rules() {
        let fake = tree();
        let found: Vec<Found> = walk(&fake, &["p/out"], &[]).collect();
        assert_eq!(
            found,
            posts(&[
                "p/Movie A",
                "p/Movie B",
                "p/Show/Season 1",
                "p/Show/Season 2"
            ])
        );
        let listed = fake.listed();
        for untouched in ["p/out", "p/.hidden", "p/link", "p/Movie B/Subs"] {
            assert!(!listed.contains(&untouched.into()), "{untouched}");
        }
    }

    #[test]
    fn a_parent_with_a_file_is_one_post() {
        let fake = tree().with("p", &["Movie A/", "notes.txt"]);
        let found: Vec<Found> = walk(&fake, &[], &[]).collect();
        assert_eq!(found, posts(&["p"]));
    }

    #[test]
    fn a_done_or_skipped_parent() {
        let fake = tree();
        let found: Vec<Found> = walk(&fake, &[], &["p"]).collect();
        assert_eq!(found, [Found::Done("p".into())]);
        assert_eq!(walk(&fake, &["p"], &[]).count(), 0);
        assert!(fake.listed().is_empty());
    }

    #[test]
    fn done_not_opened() {
        let names: Vec<String> = (0..100_000).map(|i| format!("{i:06}/")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let fake = Fake::default().with("p", &names);
        let done: Vec<String> = (0..100_000).map(|i| format!("p/{i:06}")).collect();
        let done: Vec<&str> = done.iter().map(String::as_str).collect();
        let mut count = 0;
        for found in walk(&fake, &[], &done) {
            assert_eq!(found, Found::Done(format!("p/{count:06}").into()));
            count += 1;
        }
        assert_eq!(count, 100_000);
        assert_eq!(fake.listed().len(), 1);
    }

    #[test]
    fn lazy() {
        let fake = tree();
        let mut walk = walk(&fake, &["p/out"], &[]);
        assert!(fake.listed().is_empty());
        assert_eq!(walk.next(), Some(Found::Post("p/Movie A".into())));
        let expected: Vec<PathBuf> = ["p", "p/Junk", "p/Movie A"].map(PathBuf::from).into();
        assert_eq!(fake.listed(), expected);
    }

    #[test]
    fn unlistable() {
        let fake = Fake::default().with("p", &["a/", "b/"]).with("p/b", &["x"]);
        let found: Vec<Found> = walk(&fake, &[], &[]).collect();
        assert_eq!(
            found,
            [
                Found::Failed {
                    path: "p/a".into(),
                    reason: "no such folder".into()
                },
                Found::Post("p/b".into()),
            ]
        );
    }

    #[test]
    fn junk() {
        for name in [".DS_Store", "Thumbs.db", "desktop.ini", "._a", "._"] {
            assert!(is_junk(name), "{name}");
        }
        for name in ["a", ".hidden", "thumbs.db.txt", "a._"] {
            assert!(!is_junk(name), "{name}");
        }
    }

    fn make(root: &Path, file: &str, size: usize) {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0; size]).unwrap();
    }

    #[test]
    fn real_folders() {
        let tmp = tempfile::tempdir().unwrap();
        make(tmp.path(), "d/x", 1);
        make(tmp.path(), "f", 1);
        let mut entries = RealFs.list(tmp.path()).unwrap();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(entries, [entry("d/"), entry("f")]);
        assert!(RealFs.list(&tmp.path().join("none")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_followed() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("p");
        make(tmp.path(), "outside/file", 1);
        std::fs::create_dir(&root).unwrap();
        symlink(tmp.path().join("outside"), root.join("dir")).unwrap();
        symlink(tmp.path().join("outside/file"), root.join("file")).unwrap();
        assert_eq!(
            RealFs
                .list(&root)
                .unwrap()
                .iter()
                .map(|e| e.kind)
                .collect::<Vec<_>>(),
            [Kind::Other, Kind::Other]
        );
        let mut walk = Walk::new(RealFs, root, Vec::new(), Arc::default());
        assert_eq!(walk.next(), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_without_permission() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        make(tmp.path(), "a/x", 1);
        make(tmp.path(), "b/x", 1);
        let locked = tmp.path().join("a");
        let mode = |mode| {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(0o000);
        // Root lists it anyway.
        let refused = std::fs::read_dir(&locked).is_err();
        let walk = Walk::new(RealFs, tmp.path().into(), Vec::new(), Arc::default());
        let found: Vec<Found> = walk.collect();
        mode(0o700);
        assert_eq!(found.len(), 2);
        let failed = format!("Failed {{ path: {locked:?},");
        assert_eq!(format!("{:?}", found[0]).starts_with(&failed), refused);
        assert_eq!(found[1], Found::Post(tmp.path().join("b")));
    }

    /// Windows has no files with `<` or `>` in their names.
    #[cfg(windows)]
    const ODD: &str = ".extra/a b & (c) ä";
    #[cfg(not(windows))]
    const ODD: &str = ".extra/a b & <c> ä";

    #[test]
    fn list_one_post() {
        let tmp = tempfile::tempdir().unwrap();
        let post = tmp.path().join("Movie B");
        make(&post, "movie.mkv", 5);
        make(&post, "Subs/en.srt", 3);
        make(&post, ODD, 0);
        make(&post, ".DS_Store", 9);
        make(&post, "Subs/._en.srt", 9);
        #[cfg(unix)]
        std::os::unix::fs::symlink(post.join("movie.mkv"), post.join("link")).unwrap();
        let listing = list(&post).unwrap();
        assert_eq!(listing.name, "Movie B");
        assert_eq!(listing.bytes, 8);
        let files: Vec<(&str, u64)> = listing
            .files
            .iter()
            .map(|file| (file.entry.as_str(), file.size))
            .collect();
        let odd = format!("Movie B/{ODD}");
        assert_eq!(
            files,
            [
                (odd.as_str(), 0),
                ("Movie B/Subs/en.srt", 3),
                ("Movie B/movie.mkv", 5),
            ]
        );
        assert_eq!(listing.files[2].path, post.join("movie.mkv"));
    }

    #[test]
    fn list_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let post = tmp.path().join("a");
        make(&post, "sub/.DS_Store", 1);
        let error = list(&post).unwrap_err();
        assert_eq!(error.to_string(), format!("{}: no files", post.display()));
        let missing = tmp.path().join("none");
        let error = list(&missing).unwrap_err().to_string();
        assert!(
            error.starts_with(&format!("{}: ", missing.display())),
            "{error}"
        );
    }

    /// A folder that can be listed but not searched.
    #[cfg(unix)]
    #[test]
    fn list_a_file_that_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        make(tmp.path(), "a/x", 1);
        let locked = tmp.path().join("a");
        let mode = |mode| {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(0o400);
        // Root reads it anyway.
        let refused = std::fs::symlink_metadata(locked.join("x")).is_err();
        let listed = list(&locked);
        mode(0o700);
        let prefix = format!("{}: ", locked.join("x").display());
        let error = listed.err().map(|error| error.to_string());
        assert_eq!(error.is_some_and(|text| text.starts_with(&prefix)), refused);
    }

    #[test]
    fn a_root_as_a_post_has_a_name() {
        assert_eq!(folder_name(Path::new("/")), "root");
        assert_eq!(folder_name(Path::new("/m/a")), "a");
    }

    #[cfg(unix)]
    #[test]
    fn names_that_are_not_unicode() {
        use std::os::unix::ffi::OsStrExt;
        let name = OsStr::from_bytes(b"\xff");
        let error = unicode(name, Path::new("/m/x")).unwrap_err();
        assert_eq!(error.to_string(), "/m/x: name is not Unicode");
        assert_eq!(unicode(OsStr::new("ä"), Path::new("/")).unwrap(), "ä");
        let post = Path::new("/m").join(name);
        assert!(matches!(list(&post), Err(WalkError::NotUnicode(_))));
    }
}
