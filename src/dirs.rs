//! Where the settings, the state and the staging folder are.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Whether a backslash in a pasted path is a shell's escape. On Windows it is
/// a separator.
pub const UNESCAPE: bool = !cfg!(windows);

/// The variables the folders come from.
#[derive(Debug, Clone, Default)]
pub struct Env {
    pub home: Option<PathBuf>,
    pub xdg_config: Option<PathBuf>,
    pub xdg_state: Option<PathBuf>,
    pub xdg_cache: Option<PathBuf>,
    pub appdata: Option<PathBuf>,
    pub local_appdata: Option<PathBuf>,
}

impl Env {
    pub fn from_process() -> Env {
        Env::read(std::env::var_os)
    }

    /// The variables as `var` answers for their names.
    fn read(var: impl Fn(&'static str) -> Option<OsString>) -> Env {
        let var = |name| var(name).map(PathBuf::from);
        Env {
            home: var("HOME"),
            xdg_config: var("XDG_CONFIG_HOME"),
            xdg_state: var("XDG_STATE_HOME"),
            xdg_cache: var("XDG_CACHE_HOME"),
            appdata: var("APPDATA"),
            local_appdata: var("LOCALAPPDATA"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Dirs {
    /// The folder that holds `config.toml`.
    pub config: PathBuf,
    pub state: PathBuf,
    pub staging: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum DirsError {
    #[error("{0} is not set")]
    NotSet(&'static str),
}

fn required<'a>(value: &'a Option<PathBuf>, name: &'static str) -> Result<&'a Path, DirsError> {
    value
        .as_deref()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or(DirsError::NotSet(name))
}

/// An XDG variable, or its default below the home folder. An empty or
/// relative value counts as not set.
fn xdg(value: &Option<PathBuf>, env: &Env, below_home: &str) -> Result<PathBuf, DirsError> {
    match value.as_deref().filter(|path| path.has_root()) {
        Some(path) => Ok(path.join("mcyenc")),
        None => Ok(required(&env.home, "HOME")?.join(below_home).join("mcyenc")),
    }
}

pub fn unix(env: &Env) -> Result<Dirs, DirsError> {
    Ok(Dirs {
        config: xdg(&env.xdg_config, env, ".config")?,
        state: xdg(&env.xdg_state, env, ".local/state")?,
        staging: xdg(&env.xdg_cache, env, ".cache")?.join("staging"),
    })
}

pub fn windows(env: &Env) -> Result<Dirs, DirsError> {
    let roaming = required(&env.appdata, "APPDATA")?;
    let local = required(&env.local_appdata, "LOCALAPPDATA")?.join("mcyenc");
    Ok(Dirs {
        config: roaming.join("mcyenc"),
        state: local.join("state"),
        staging: local.join("staging"),
    })
}

/// The folders of this system.
pub fn resolve(env: &Env) -> Result<Dirs, DirsError> {
    #[cfg(windows)]
    {
        windows(env)
    }
    #[cfg(not(windows))]
    {
        unix(env)
    }
}

/// Creates a folder and what is missing above it, for the owner only. A
/// folder that is already there keeps its permissions.
pub fn create_private(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Options for a file only its owner may read, when they create it.
fn private() -> OpenOptions {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Opens a file to read it and to append to it, creating it for the owner
/// only.
pub fn open_private_append(path: &Path) -> io::Result<File> {
    private().read(true).append(true).create(true).open(path)
}

/// Opens a file to write it from its start, creating it for the owner only or
/// emptying the one that is there.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    private().write(true).create(true).truncate(true).open(path)
}

/// Takes a file that others may read or write from them: mode 0600. A folder
/// is left as it is, and so is every file on a system without these modes.
/// Best effort: a file another user owns cannot be changed and is still to be
/// read, and reading a missing one says so itself.
pub fn make_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let open = fs::metadata(path)
            .is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o077 != 0);
        if open {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Which file this is: its device and its number there. Another file in its
/// place, or a link to one, has another. Windows does not tell.
#[cfg(unix)]
pub fn file_id(metadata: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
pub fn file_id(_: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// Where a path leads, with every symbolic link on the way followed. What is
/// not there yet keeps its spelling, below the part that is there.
pub fn resolved(path: &Path) -> PathBuf {
    if let Ok(found) = fs::canonicalize(path) {
        return found;
    }
    match (path.parent(), path.file_name()) {
        (Some(above), Some(name)) => resolved(above).join(name),
        _ => path.to_path_buf(),
    }
}

/// Replaces a file as a whole, for the owner only: a reader finds the old
/// content or the new.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = path.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    // Left by a run that was killed and had the same process id.
    let _ = fs::remove_file(&temporary);
    let written = private()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temporary, path))
        .map(|()| sync_folder(path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// The folder a file is in: `.` for a bare name.
#[cfg(unix)]
fn folder_of(path: &Path) -> &Path {
    path.parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Puts a rename in the folder of `path` on disk, where that can be done. A
/// network share may refuse to sync a folder, and the file is already written,
/// synced and renamed: a refusal is not a failed write.
#[cfg(unix)]
fn sync_folder(path: &Path) {
    let _ = File::open(folder_of(path)).and_then(|folder| folder.sync_all());
}

#[cfg(not(unix))]
fn sync_folder(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(text: &str) -> Option<PathBuf> {
        Some(PathBuf::from(text))
    }

    #[test]
    fn unix_without_xdg() {
        let env = Env {
            home: path("/home/u"),
            ..Env::default()
        };
        let dirs = unix(&env).unwrap();
        assert_eq!(dirs.config, PathBuf::from("/home/u/.config/mcyenc"));
        assert_eq!(dirs.state, PathBuf::from("/home/u/.local/state/mcyenc"));
        assert_eq!(dirs.staging, PathBuf::from("/home/u/.cache/mcyenc/staging"));
    }

    #[test]
    fn unix_with_xdg() {
        let env = Env {
            xdg_config: path("/c"),
            xdg_state: path("/s"),
            xdg_cache: path("/k"),
            ..Env::default()
        };
        let dirs = unix(&env).unwrap();
        assert_eq!(dirs.config, PathBuf::from("/c/mcyenc"));
        assert_eq!(dirs.state, PathBuf::from("/s/mcyenc"));
        assert_eq!(dirs.staging, PathBuf::from("/k/mcyenc/staging"));
    }

    #[test]
    fn unix_ignores_empty_and_relative_xdg() {
        let env = Env {
            home: path("/home/u"),
            xdg_config: path(""),
            xdg_state: path("state"),
            ..Env::default()
        };
        let dirs = unix(&env).unwrap();
        assert_eq!(dirs.config, PathBuf::from("/home/u/.config/mcyenc"));
        assert_eq!(dirs.state, PathBuf::from("/home/u/.local/state/mcyenc"));
    }

    #[test]
    fn unix_without_home() {
        for home in [None, path("")] {
            let env = Env {
                home,
                xdg_config: path("/c"),
                ..Env::default()
            };
            assert_eq!(unix(&env).unwrap_err().to_string(), "HOME is not set");
        }
    }

    #[test]
    fn windows_folders() {
        let env = Env {
            appdata: path("roaming"),
            local_appdata: path("local"),
            ..Env::default()
        };
        let dirs = windows(&env).unwrap();
        assert_eq!(dirs.config, Path::new("roaming").join("mcyenc"));
        assert_eq!(dirs.state, Path::new("local").join("mcyenc").join("state"));
        assert_eq!(
            dirs.staging,
            Path::new("local").join("mcyenc").join("staging")
        );
    }

    #[test]
    fn windows_without_variables() {
        let env = Env {
            local_appdata: path("local"),
            ..Env::default()
        };
        assert_eq!(windows(&env).unwrap_err().to_string(), "APPDATA is not set");
        let env = Env {
            appdata: path("roaming"),
            local_appdata: path(""),
            ..Env::default()
        };
        assert_eq!(
            windows(&env).unwrap_err().to_string(),
            "LOCALAPPDATA is not set"
        );
    }

    #[test]
    fn from_process_reads_the_variables() {
        let env = Env::from_process();
        for (field, name) in [
            (env.home, "HOME"),
            (env.xdg_config, "XDG_CONFIG_HOME"),
            (env.xdg_state, "XDG_STATE_HOME"),
            (env.xdg_cache, "XDG_CACHE_HOME"),
            (env.appdata, "APPDATA"),
            (env.local_appdata, "LOCALAPPDATA"),
        ] {
            assert_eq!(field, std::env::var_os(name).map(PathBuf::from), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_on_unix() {
        let env = Env {
            home: path("/home/u"),
            ..Env::default()
        };
        assert_eq!(resolve(&env).unwrap(), unix(&env).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn resolve_on_windows() {
        let env = Env {
            appdata: path("roaming"),
            local_appdata: path("local"),
            ..Env::default()
        };
        assert_eq!(resolve(&env).unwrap(), windows(&env).unwrap());
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn private_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a/b");
        create_private(&dir).unwrap();
        create_private(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&tmp.path().join("a")), 0o700);

        write_private(&dir.join("f"), b"x").unwrap();
        assert_eq!(mode(&dir.join("f")), 0o600);

        open_private_append(&dir.join("g")).unwrap();
        assert_eq!(mode(&dir.join("g")), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn create_private_file_is_for_the_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        create_private_file(&tmp.path().join("f")).unwrap();
        assert_eq!(mode(&tmp.path().join("f")), 0o600);
    }

    #[test]
    fn create_private_file_empties_an_existing_one() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("f");
        std::fs::write(&file, "longer").unwrap();
        create_private_file(&file).unwrap().write_all(b"x").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"x");
    }

    fn names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    #[test]
    fn write_private_replaces_and_leaves_no_temporary() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("f");
        write_private(&file, b"one").unwrap();
        write_private(&file, b"two").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
        assert_eq!(names(tmp.path()), ["f"]);
    }

    #[test]
    fn write_private_failure_leaves_no_temporary() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("d")).unwrap();
        assert!(write_private(&tmp.path().join("d"), b"x").is_err());
        assert_eq!(names(tmp.path()), ["d"]);
        assert!(write_private(&tmp.path().join("no/f"), b"x").is_err());
    }

    #[test]
    fn each_variable_has_its_field() {
        let env = Env::read(|name| Some(name.into()));
        assert_eq!(env.home, path("HOME"));
        assert_eq!(env.xdg_config, path("XDG_CONFIG_HOME"));
        assert_eq!(env.xdg_state, path("XDG_STATE_HOME"));
        assert_eq!(env.xdg_cache, path("XDG_CACHE_HOME"));
        assert_eq!(env.appdata, path("APPDATA"));
        assert_eq!(env.local_appdata, path("LOCALAPPDATA"));
    }

    #[cfg(unix)]
    #[test]
    fn resolved_follows_the_links() {
        let tmp = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir(tmp.path().join("folder")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("folder"), tmp.path().join("link")).unwrap();
        assert_eq!(resolved(&tmp.path().join("link")), real.join("folder"));
        // Not there yet, below a link.
        let missing = tmp.path().join("link").join("new").join("deeper");
        assert_eq!(resolved(&missing), real.join("folder/new/deeper"));
        // Nothing of it is there.
        assert_eq!(resolved(Path::new("no/such")), Path::new("no/such"));
    }

    #[cfg(unix)]
    #[test]
    fn file_id_tells_files_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let id = |name: &str| {
            let found = std::fs::symlink_metadata(tmp.path().join(name)).unwrap();
            file_id(&found)
        };
        std::fs::write(tmp.path().join("a"), "x").unwrap();
        std::fs::write(tmp.path().join("b"), "x").unwrap();
        std::fs::hard_link(tmp.path().join("a"), tmp.path().join("same")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("a"), tmp.path().join("link")).unwrap();
        assert!(id("a").is_some());
        assert_eq!(id("a"), id("same"));
        assert_ne!(id("a"), id("b"));
        assert_ne!(id("a"), id("link"));
    }

    /// A folder that cannot be opened cannot be synced, as on some network
    /// shares. The file is in place by then.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_synced_is_not_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        let set =
            |mode| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        set(0o300);
        let written = write_private(&dir.join("a"), b"x");
        set(0o700);
        written.unwrap();
        assert_eq!(names(&dir), ["a"]);
    }

    #[cfg(unix)]
    #[test]
    fn the_folder_of_a_bare_name() {
        assert_eq!(folder_of(Path::new("f")), Path::new("."));
        assert_eq!(folder_of(Path::new("a/f")), Path::new("a"));
    }

    #[cfg(unix)]
    #[test]
    fn make_private_closes_files_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let set = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        let file = tmp.path().join("f");
        std::fs::write(&file, "").unwrap();
        set(&file, 0o400);
        make_private(&file);
        assert_eq!(mode(&file), 0o400);
        set(&file, 0o444);
        make_private(&file);
        assert_eq!(mode(&file), 0o600);
        let dir = tmp.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        set(&dir, 0o755);
        make_private(&dir);
        assert_eq!(mode(&dir), 0o755);
        // Nothing to change: reading it says what is wrong.
        make_private(&tmp.path().join("none"));
    }
}
