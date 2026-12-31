//! Paths as a person types or pastes them.

use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf, is_separator};

/// The path a person means: without the quotes around it or, where there are
/// none, without the backslashes a shell needs before a space or a sign, and
/// with a leading `~` as the home folder. `unescape` is `dirs::UNESCAPE`.
pub fn clean(input: &str, home: Option<&Path>, unescape: bool) -> PathBuf {
    let text = input.trim();
    match unquoted(text) {
        Some(inner) => expand(inner, home),
        None if unescape => expand(&unescaped(input.trim_start()), home),
        None => expand(text, home),
    }
}

/// The text `clean` makes this path of: in quotes where it would take
/// something away, like the space at the end of a name.
pub fn as_typed(path: &str, unescape: bool) -> String {
    if clean(path, None, unescape) == Path::new(path) {
        path.to_owned()
    } else {
        format!("'{path}'")
    }
}

/// Symbolic links are not resolved. Without a separator at the end, which a
/// completed name has. An empty path stays empty.
pub fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path)
        .unwrap_or(path)
        .components()
        .collect()
}

/// One spelling for a folder that is there, however it was typed: an uploaded
/// folder is known by its path. `folder` is absolute. Each name is spelled as
/// on the disk, except the name of a symbolic link and what is not there.
/// `..` is folded where that leads to the same folder, which it does not after
/// some symbolic links. A link is never replaced by what it leads to.
pub fn normal(folder: &Path) -> PathBuf {
    let folded = folded(folder);
    let on_disk = |path: &Path| std::fs::canonicalize(path).ok();
    match on_disk(folder) {
        Some(disk) if on_disk(&folded).as_ref() == Some(&disk) => spelled(&folded),
        _ => spelled(folder),
    }
}

/// `input` with the folder name at its end completed as far as it is unique,
/// with a separator when it is the only one. None when nothing completes,
/// which includes an input that ends with a separator: that name is finished.
pub fn complete(input: &str, home: Option<&Path>) -> Option<String> {
    let start = input.rfind(is_separator).map_or(0, |at| at + 1);
    let (folder, typed) = input.split_at(start);
    if typed.is_empty() {
        return None;
    }
    let names: Vec<String> = std::fs::read_dir(Path::new(".").join(expand(folder, home)))
        .ok()?
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(typed))
        .collect();
    let (first, others) = names.split_first()?;
    if others.is_empty() {
        return Some(format!("{folder}{first}{MAIN_SEPARATOR}"));
    }
    let common = others.iter().fold(first.as_str(), |a, b| shared(a, b));
    (common.len() > typed.len()).then(|| format!("{folder}{common}"))
}

fn unquoted(text: &str) -> Option<&str> {
    ['\'', '"']
        .into_iter()
        .find_map(|quote| text.strip_prefix(quote)?.strip_suffix(quote))
}

/// A shell escapes spaces and signs, never a letter or a digit: a backslash
/// before one of those is part of the name. Spaces at the end go, except the
/// ones that are escaped.
fn unescaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut end = 0;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let escaped = chars.next_if(|next| c == '\\' && !next.is_alphanumeric());
        out.push(escaped.unwrap_or(c));
        if escaped.is_some() || !c.is_whitespace() {
            end = out.len();
        }
    }
    out.truncate(end);
    out
}

fn expand(text: &str, home: Option<&Path>) -> PathBuf {
    let below = text
        .strip_prefix('~')
        .filter(|rest| rest.is_empty() || rest.starts_with(is_separator));
    match (below, home) {
        (Some(rest), Some(home)) => home.join(rest.trim_start_matches(is_separator)),
        _ => PathBuf::from(text),
    }
}

/// The start both names have.
fn shared<'a>(a: &'a str, b: &str) -> &'a str {
    let len = a
        .chars()
        .zip(b.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    &a[..len]
}

fn folded(path: &Path) -> PathBuf {
    let mut folded = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            folded.pop();
        } else {
            folded.push(component);
        }
    }
    folded
}

/// The path with the disk's spelling of its names. A disk can open a folder
/// under several: in other letter case, or with an accent as a character of
/// its own.
fn spelled(path: &Path) -> PathBuf {
    let mut spelled = PathBuf::new();
    for component in path.components() {
        spelled.push(component);
        let on_disk = match component {
            Component::RootDir => root_on_disk(&spelled),
            Component::Normal(_) => name_on_disk(&spelled),
            _ => None,
        };
        spelled = on_disk.unwrap_or(spelled);
    }
    spelled
}

/// The path with the disk's spelling of its last name. None for a symbolic
/// link, which resolves to another name, and for what is not there.
fn name_on_disk(path: &Path) -> Option<PathBuf> {
    let found = std::fs::symlink_metadata(path).ok()?;
    let disk = std::fs::canonicalize(path).ok();
    let disk = disk.filter(|_| !found.is_symlink())?;
    Some(path.with_file_name(disk.file_name()?))
}

fn root_on_disk(root: &Path) -> Option<PathBuf> {
    in_disk_case(root, &std::fs::canonicalize(root).ok()?)
}

/// `disk`, the resolved form of a root, where the two differ in the case of
/// letters at most: a drive can resolve to a share, and then stays. Windows
/// resolves `C:\` to `\\?\C:\` and `\\nas\x\` to `\\?\UNC\nas\x\`.
fn in_disk_case(root: &Path, disk: &Path) -> Option<PathBuf> {
    let disk = disk.to_str()?;
    let disk = match disk.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => disk.strip_prefix(r"\\?\").unwrap_or(disk).to_owned(),
    };
    let letters = |root: &str| root.trim_end_matches(is_separator).to_lowercase();
    (letters(root.to_str()?) == letters(&disk)).then(|| PathBuf::from(disk))
}

#[cfg(test)]
mod tests {
    use super::super::testing::on_disk;
    use super::*;

    fn home() -> Option<&'static Path> {
        Some(Path::new("/home/user"))
    }

    #[test]
    fn quotes_are_stripped() {
        let expected = Path::new("/home/user/a b");
        assert_eq!(clean("'~/a b'", home(), true), expected);
        assert_eq!(clean("\"~/a b\"", home(), false), expected);
        assert_eq!(clean(" '/a b' ", home(), true), Path::new("/a b"));
    }

    #[test]
    fn what_is_quoted_has_no_escapes() {
        assert_eq!(clean(r"'/a\ b'", home(), true), Path::new(r"/a\ b"));
    }

    #[test]
    fn a_quote_of_the_name_stays() {
        assert_eq!(clean("'", home(), true), Path::new("'"));
        assert_eq!(clean("/a/b's", home(), true), Path::new("/a/b's"));
        assert_eq!(clean("/a/'b'", home(), true), Path::new("/a/'b'"));
    }

    #[test]
    fn escapes_are_removed_when_asked() {
        let expected = Path::new("/home/user/a b");
        assert_eq!(clean(r"~/a\ b", home(), true), expected);
        assert_eq!(
            clean(r"/m/It\'s\ \(a\)\ \&\ \\b", home(), true),
            Path::new(r"/m/It's (a) & \b")
        );
        assert_eq!(clean(r"/a\ b", home(), false), Path::new(r"/a\ b"));
    }

    #[test]
    fn a_backslash_that_escapes_nothing_stays() {
        assert_eq!(clean(r"/a\b", home(), true), Path::new(r"/a\b"));
        assert_eq!(clean(r"/a\", home(), true), Path::new(r"/a\"));
    }

    #[test]
    fn an_escaped_space_at_the_end_stays() {
        assert_eq!(clean(r"/m/Name\ ", home(), true), Path::new("/m/Name "));
        assert_eq!(clean(r" /m/a\ b\   ", home(), true), Path::new("/m/a b "));
        assert_eq!(clean("/m/Name  ", home(), true), Path::new("/m/Name"));
        assert_eq!(clean("/m/Name  ", home(), false), Path::new("/m/Name"));
    }

    #[test]
    fn a_saved_path_is_found_again() {
        for path in ["/m/Name ", r"/m/a\ b", "/m/a b", "/m/it's", "~/a"] {
            for unescape in [true, false] {
                let text = as_typed(path, unescape);
                assert_eq!(clean(&text, None, unescape), Path::new(path));
            }
        }
        assert_eq!(as_typed("/m/a b", true), "/m/a b");
        assert_eq!(as_typed("/m/Name ", true), "'/m/Name '");
        assert_eq!(as_typed("", true), "");
    }

    #[test]
    fn a_leading_tilde_is_the_home_folder() {
        assert_eq!(clean("~", home(), true), Path::new("/home/user"));
        assert_eq!(clean("~/", home(), true), Path::new("/home/user"));
        assert_eq!(clean("~//a", home(), true), Path::new("/home/user/a"));
        assert_eq!(clean("~a/b", home(), true), Path::new("~a/b"));
        assert_eq!(clean("/a/~", home(), true), Path::new("/a/~"));
    }

    #[test]
    fn without_a_home_folder_a_tilde_stays() {
        assert_eq!(clean("~/a", None, true), Path::new("~/a"));
        assert_eq!(clean("/a/b", None, true), Path::new("/a/b"));
    }

    /// A folder with subfolders of these names and a file `Movie.txt`.
    fn tree(folders: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for folder in folders {
            std::fs::create_dir(dir.path().join(folder)).unwrap();
        }
        std::fs::write(dir.path().join("Movie.txt"), "").unwrap();
        dir
    }

    fn complete_in(dir: &Path, typed: &str) -> Option<String> {
        let folder = format!("{}{MAIN_SEPARATOR}", dir.display());
        let text = complete(&format!("{folder}{typed}"), None)?;
        Some(text.strip_prefix(&folder).unwrap().to_owned())
    }

    #[test]
    fn one_match_completes_with_a_separator() {
        let dir = tree(&["Movies", "Shows"]);
        let expected = Some(format!("Movies{MAIN_SEPARATOR}"));
        assert_eq!(complete_in(dir.path(), "Mo"), expected);
        assert_eq!(complete_in(dir.path(), "Movies"), expected);
    }

    #[test]
    fn several_matches_complete_to_what_they_share() {
        let dir = tree(&["Movie A", "Movie Bä", "Movie Bö", "Mu", "Möwe"]);
        assert_eq!(complete_in(dir.path(), "Mov").as_deref(), Some("Movie "));
        assert_eq!(complete_in(dir.path(), "Movie ").as_deref(), None);
        assert_eq!(
            complete_in(dir.path(), "Movie B").as_deref(),
            None,
            "ä and ö share a byte, not a letter"
        );
        assert_eq!(complete_in(dir.path(), "M").as_deref(), None);
    }

    #[test]
    fn a_name_that_starts_another_one_is_what_they_share() {
        let dir = tree(&["Show", "Show B", "Show C"]);
        assert_eq!(complete_in(dir.path(), "S").as_deref(), Some("Show"));
        assert_eq!(complete_in(dir.path(), "Show").as_deref(), None);
    }

    #[test]
    fn nothing_completes_without_a_match() {
        let dir = tree(&["Movies"]);
        assert_eq!(complete_in(dir.path(), "x"), None);
        assert_eq!(complete_in(&dir.path().join("missing"), "Mo"), None);
    }

    #[test]
    fn files_are_not_offered() {
        let dir = tree(&[]);
        assert_eq!(complete_in(dir.path(), "Mo"), None);
    }

    #[test]
    fn a_finished_folder_name_does_not_complete() {
        let dir = tree(&["Movies"]);
        assert_eq!(complete_in(dir.path(), ""), None);
        assert_eq!(complete("", None), None);
    }

    #[test]
    fn a_tilde_completes_and_stays() {
        let dir = tree(&["Movies"]);
        assert_eq!(
            complete("~/Mo", Some(dir.path())),
            Some(format!("~/Movies{MAIN_SEPARATOR}"))
        );
    }

    #[test]
    fn a_relative_name_completes() {
        // Tests run in the folder that holds Cargo.toml.
        assert_eq!(complete("sr", None), Some(format!("src{MAIN_SEPARATOR}")));
    }

    #[test]
    fn dots_are_folded() {
        let dir = tree(&["a", "b"]);
        let root = on_disk(dir.path());
        let expected = root.join("a");
        for typed in ["a", "./a", "b/../a", "b/.././a/../a"] {
            let found = normal(&root.join(typed));
            assert_eq!(found.as_os_str(), expected.as_os_str());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_keeps_its_name_and_what_is_below_does_not() {
        let dir = tree_with_link();
        let link = dir.path().join("link");
        let typed = link.join("X");
        assert_normal(&typed, &link.join("x"), typed.exists());
        // The same letters as its target, in another case.
        let other = dir.path().join("INNER");
        std::os::unix::fs::symlink(dir.path().join("deep/inner"), &other).unwrap();
        assert_eq!(normal(&other).as_os_str(), other.as_os_str());
        assert_eq!(normal(&other.join("x")), other.join("x"));
    }

    #[test]
    fn a_missing_folder_is_kept_as_typed() {
        let dir = tree(&["a"]);
        // Name by name, for the separators of this system.
        let missing = on_disk(dir.path()).join("a").join("..").join("missing");
        assert_eq!(normal(&missing).as_os_str(), missing.as_os_str());
    }

    /// `link` leads to `deep/inner`, so `link/..` is `deep`.
    #[cfg(unix)]
    fn tree_with_link() -> tempfile::TempDir {
        let dir = tree(&["deep", "deep/inner", "deep/other", "deep/inner/x"]);
        std::os::unix::fs::symlink(dir.path().join("deep/inner"), dir.path().join("link")).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn dots_after_a_symlink_are_kept() {
        let dir = tree_with_link();
        let typed = dir.path().join("link/../other");
        // What folding would give is missing, then it is another folder.
        assert_eq!(normal(&typed).as_os_str(), typed.as_os_str());
        std::fs::create_dir(dir.path().join("other")).unwrap();
        assert_eq!(normal(&typed).as_os_str(), typed.as_os_str());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_not_replaced_by_its_target() {
        let dir = tree_with_link();
        let link = dir.path().join("link");
        assert_eq!(normal(&link), link);
        let below = normal(&link.join("x/../x"));
        assert_eq!(below.as_os_str(), link.join("x").as_os_str());
    }

    /// `Märchen` with the ä as one letter, and as an a and the dots over it.
    const COMPOSED: &str = "M\u{e4}rchen";
    const DECOMPOSED: &str = "Ma\u{308}rchen";

    /// What `normal` makes of `typed` where a disk has `stored`. `is_same`
    /// says whether the disk opens the one under the name of the other: a disk
    /// that keeps two spellings apart does not, and the typed one stays.
    #[track_caller]
    fn assert_normal(typed: &Path, stored: &Path, is_same: bool) {
        let expected = [typed, stored][usize::from(is_same)];
        assert_eq!(normal(typed).as_os_str(), expected.as_os_str());
        assert_eq!(normal(stored).as_os_str(), stored.as_os_str());
    }

    #[test]
    fn each_name_is_spelled_as_on_the_disk() {
        for (made, other) in [
            (COMPOSED, DECOMPOSED),
            (DECOMPOSED, COMPOSED),
            ("Movie", "mOVIE"),
        ] {
            let dir = tree(&[made]);
            let root = on_disk(dir.path());
            let names = std::fs::read_dir(&root).unwrap();
            // A disk may store another spelling than it was given.
            let stored = names
                .map(|entry| entry.unwrap().path())
                .find(|path| path.is_dir())
                .unwrap();
            std::fs::create_dir(stored.join("Below")).unwrap();
            let typed = root.join(other);
            let is_same = typed.exists();
            assert_normal(&typed, &stored, is_same);
            let below = stored.join("Below");
            assert_normal(&typed.join("Below"), &below, is_same);
            let lower = typed.join("bELOW");
            assert_normal(&lower, &below, lower.exists());
            assert_normal(&typed.join("missing"), &stored.join("missing"), is_same);
        }
    }

    #[test]
    fn the_case_of_a_root_is_the_one_on_disk() {
        let cases = [
            ("/", "/", Some("/")),
            // What Windows answers.
            (r"c:\", r"\\?\C:\", Some(r"C:\")),
            (r"\\nas\x\", r"\\?\UNC\NAS\X\", Some(r"\\NAS\X\")),
            (r"\\nas\möwe\", r"\\?\UNC\nas\Möwe\", Some(r"\\nas\Möwe\")),
            (r"\\nas\x\", r"\\?\UNC\nas\X\", Some(r"\\nas\X\")),
            // A drive that is a share.
            (r"Z:\", r"\\?\UNC\nas\x\", None),
        ];
        for (typed, disk, expected) in cases {
            let found = in_disk_case(Path::new(typed), Path::new(disk));
            assert_eq!(found.as_deref(), expected.map(Path::new));
        }
    }
}
