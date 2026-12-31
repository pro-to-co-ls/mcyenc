//! The settings file.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::dirs;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: Server,
    pub proxy: Proxy,
    pub post: Post,
    pub folders: Folders,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Server {
    pub host: String,
    #[serde(deserialize_with = "number")]
    pub port: u16,
    pub username: String,
    pub password: String,
    #[serde(deserialize_with = "number")]
    pub connections: u16,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Proxy {
    /// Empty: direct connection.
    pub host: String,
    #[serde(deserialize_with = "number")]
    pub port: u16,
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Post {
    pub groups: Vec<String>,
    #[serde(deserialize_with = "number")]
    pub article_size: u64,
    #[serde(deserialize_with = "number")]
    pub recovery_percent: u8,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Folders {
    pub parent: String,
    pub destination: String,
    pub staging: String,
}

impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &"***")
            .field("connections", &self.connections)
            .finish()
    }
}

impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Proxy")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &"***")
            .finish()
    }
}

impl Default for Server {
    fn default() -> Server {
        Server {
            host: String::new(),
            port: 563,
            username: String::new(),
            password: String::new(),
            connections: 10,
        }
    }
}

impl Default for Proxy {
    fn default() -> Proxy {
        Proxy {
            host: String::new(),
            port: 1080,
            username: String::new(),
            password: String::new(),
        }
    }
}

impl Default for Post {
    fn default() -> Post {
        Post {
            groups: vec!["alt.binaries.misc".into()],
            article_size: 716_800,
            recovery_percent: 10,
        }
    }
}

/// A number too large or negative for its key reads as 0, which `check`
/// refuses for every key, so the error names the key and its range.
fn number<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: TryFrom<i64> + Default,
{
    let value = i64::deserialize(deserializer)?;
    Ok(T::try_from(value).unwrap_or_default())
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{key}: {reason}")]
    Invalid {
        key: &'static str,
        reason: &'static str,
    },
    #[error("line {line}: {message}")]
    Parse { line: usize, message: String },
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
}

fn require(ok: bool, key: &'static str, reason: &'static str) -> Result<(), ConfigError> {
    ok.then_some(()).ok_or(ConfigError::Invalid { key, reason })
}

impl Config {
    pub fn check(&self) -> Result<(), ConfigError> {
        let Config {
            server,
            proxy,
            post,
            folders,
        } = self;
        for (key, text) in [
            ("server.host", &server.host),
            ("server.username", &server.username),
            ("server.password", &server.password),
            ("proxy.host", &proxy.host),
            ("proxy.username", &proxy.username),
            ("proxy.password", &proxy.password),
            ("folders.parent", &folders.parent),
            ("folders.destination", &folders.destination),
            ("folders.staging", &folders.staging),
        ] {
            require(
                !text.contains(char::is_control),
                key,
                "must not hold control characters",
            )?;
        }
        require(
            server.username.is_empty() || !server.host.is_empty(),
            "server.host",
            "must not be empty",
        )?;
        let port = "must be 1 to 65535";
        require(server.port > 0, "server.port", port)?;
        require(proxy.port > 0, "proxy.port", port)?;
        require(
            (1..=100).contains(&server.connections),
            "server.connections",
            "must be 1 to 100",
        )?;
        require(
            (100_000..=4_000_000).contains(&post.article_size)
                && post.article_size.is_multiple_of(4),
            "post.article_size",
            "must be 100000 to 4000000 and a multiple of 4",
        )?;
        require(
            (1..=100).contains(&post.recovery_percent),
            "post.recovery_percent",
            "must be 1 to 100",
        )?;
        require(
            !post.groups.is_empty(),
            "post.groups",
            "must name at least one group",
        )?;
        let allowed = |c: char| matches!(c, 'a'..='z' | '0'..='9' | '+' | '_' | '.' | '-');
        require(
            post.groups
                .iter()
                .all(|group| !group.is_empty() && group.chars().all(allowed)),
            "post.groups",
            "only a-z, 0-9 and + _ . - are allowed",
        )
    }

    /// Whether there is enough to log in with.
    pub fn has_server(&self) -> bool {
        let server = &self.server;
        !server.host.is_empty() && !server.username.is_empty() && !server.password.is_empty()
    }
}

/// A parser's message without the value it found, which may be a password
/// typed in the wrong place. A message about the syntax quotes no value.
pub(crate) fn plain(message: &str) -> String {
    let quotes = ["invalid type: ", "invalid value: ", "unknown variant "];
    if !quotes.iter().any(|start| message.starts_with(start)) {
        return message.to_string();
    }
    let expected = message
        .rsplit_once(", expected ")
        .map(|(_, expected)| expected);
    match expected {
        Some("a string" | "path string") => "expected a string",
        Some("i64" | "u64" | "u32" | "u16" | "u8") => "expected a number",
        Some("a sequence") => "expected a list",
        Some(table) if table.starts_with("struct ") => "expected a table",
        _ => "wrong value",
    }
    .to_string()
}

fn parse_error(text: &str, error: &toml::de::Error) -> ConfigError {
    let start = error.span().map_or(0, |span| span.start);
    let before = &text.as_bytes()[..start];
    ConfigError::Parse {
        line: before.iter().filter(|&&byte| byte == b'\n').count() + 1,
        message: plain(error.message()).replace('\n', ", "),
    }
}

/// The checked settings, or `None` when there is no file.
pub fn load(path: &Path) -> Result<Option<Config>, ConfigError> {
    dirs::make_private(path);
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            let path = path.to_path_buf();
            return Err(ConfigError::Io { path, source });
        }
    };
    let config: Config = toml::from_str(&text).map_err(|error| parse_error(&text, &error))?;
    config.check()?;
    Ok(Some(config))
}

pub fn save(path: &Path, config: &Config) -> Result<(), ConfigError> {
    let folder = path.parent().unwrap_or(Path::new("."));
    toml::to_string(config)
        .map_err(io::Error::other)
        .and_then(|text| {
            dirs::create_private(folder)?;
            dirs::write_private(path, text.as_bytes())
        })
        .map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Config {
        let mut config = Config::default();
        config.server.host = "news.example.com".into();
        config.server.username = "u".into();
        config.server.password = "p \"q\" \\ &".into();
        config.folders.parent = "/m/Filme ä".into();
        config
    }

    fn load_text(text: &str) -> Result<Option<Config>, ConfigError> {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        load(&path)
    }

    fn error_of(text: &str) -> String {
        load_text(text).unwrap_err().to_string()
    }

    #[test]
    fn defaults() {
        let config = Config::default();
        assert_eq!(config.server.port, 563);
        assert_eq!(config.server.connections, 10);
        assert_eq!(config.proxy.port, 1080);
        assert_eq!(config.post.groups, ["alt.binaries.misc"]);
        assert_eq!(config.post.article_size, 716_800);
        assert_eq!(config.post.recovery_percent, 10);
        assert_eq!(config.server.host, "");
        assert_eq!(config.server.username, "");
        assert_eq!(config.server.password, "");
        assert_eq!(config.proxy.host, "");
        assert_eq!(config.proxy.username, "");
        assert_eq!(config.proxy.password, "");
        assert_eq!(config.folders.parent, "");
        assert_eq!(config.folders.destination, "");
        assert_eq!(config.folders.staging, "");
        config.check().unwrap();
    }

    #[test]
    fn missing_keys_take_their_defaults() {
        assert_eq!(load_text("").unwrap(), Some(Config::default()));
        let config = load_text("[server]\nhost = \"h\"\n[proxy]\n[post]\n[folders]\n")
            .unwrap()
            .unwrap();
        assert_eq!(config.server.host, "h");
        assert_eq!(config.server.port, 563);
    }

    #[test]
    fn save_then_load() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("new/config.toml");
        save(&path, &full()).unwrap();
        assert_eq!(load(&path).unwrap(), Some(full()));
        let text = std::fs::read_to_string(&path).unwrap();
        for section in ["[server]", "[proxy]", "[post]", "[folders]"] {
            assert!(text.contains(section));
        }
    }

    #[cfg(unix)]
    #[test]
    fn saved_for_the_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("new/config.toml");
        save(&path, &full()).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }

    #[test]
    fn no_file() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(load(&tmp.path().join("config.toml")).unwrap(), None);
    }

    #[test]
    fn unreadable_and_unwritable() {
        let tmp = tempfile::tempdir().unwrap();
        let error = load(tmp.path()).unwrap_err().to_string();
        assert!(error.starts_with(&tmp.path().display().to_string()));
        // A file where the folder should be.
        std::fs::write(tmp.path().join("f"), "").unwrap();
        assert!(save(&tmp.path().join("f/config.toml"), &full()).is_err());
        // A folder where the file should be.
        std::fs::create_dir(tmp.path().join("d")).unwrap();
        assert!(save(&tmp.path().join("d"), &full()).is_err());
    }

    #[test]
    fn parse_errors_name_the_line() {
        let error = error_of("[server]\nhost = \"h\"\nport = \n");
        assert!(error.starts_with("line 3: "), "{error}");
        let error = error_of("[server]\nport = \"x\"\n");
        assert!(error.starts_with("line 2: "), "{error}");
        assert!(!error.contains('\n'), "{error}");
    }

    #[test]
    fn ranges() {
        let port = "must be 1 to 65535";
        let connections = "must be 1 to 100";
        let size = "must be 100000 to 4000000 and a multiple of 4";
        let percent = "must be 1 to 100";
        for (text, expected) in [
            ("[server]\nport = 0", format!("server.port: {port}")),
            ("[server]\nport = 65536", format!("server.port: {port}")),
            ("[server]\nport = -1", format!("server.port: {port}")),
            ("[proxy]\nport = 0", format!("proxy.port: {port}")),
            ("[proxy]\nport = 70000", format!("proxy.port: {port}")),
            (
                "[server]\nconnections = 0",
                format!("server.connections: {connections}"),
            ),
            (
                "[server]\nconnections = 101",
                format!("server.connections: {connections}"),
            ),
            (
                "[post]\narticle_size = 99996",
                format!("post.article_size: {size}"),
            ),
            (
                "[post]\narticle_size = 4000004",
                format!("post.article_size: {size}"),
            ),
            (
                "[post]\narticle_size = 100002",
                format!("post.article_size: {size}"),
            ),
            (
                "[post]\nrecovery_percent = 0",
                format!("post.recovery_percent: {percent}"),
            ),
            (
                "[post]\nrecovery_percent = 101",
                format!("post.recovery_percent: {percent}"),
            ),
            (
                "[post]\nrecovery_percent = 300",
                format!("post.recovery_percent: {percent}"),
            ),
            (
                "[post]\ngroups = []",
                "post.groups: must name at least one group".into(),
            ),
            (
                "[post]\ngroups = [\"a.b\", \"\"]",
                "post.groups: only a-z, 0-9 and + _ . - are allowed".into(),
            ),
            (
                "[post]\ngroups = [\"alt.Binaries\"]",
                "post.groups: only a-z, 0-9 and + _ . - are allowed".into(),
            ),
            (
                "[server]\nusername = \"u\"",
                "server.host: must not be empty".into(),
            ),
        ] {
            assert_eq!(error_of(text), expected, "{text}");
        }
    }

    #[test]
    fn edges_that_pass() {
        for text in [
            "[server]\nport = 1\nconnections = 1",
            "[server]\nport = 65535\nconnections = 100",
            "[proxy]\nport = 65535",
            "[post]\narticle_size = 100000\nrecovery_percent = 1",
            "[post]\narticle_size = 4000000\nrecovery_percent = 100",
            "[post]\ngroups = [\"az09+_.-\"]",
            "[server]\nhost = \"h\"\nusername = \"u\"",
        ] {
            load_text(text).unwrap();
        }
    }

    #[test]
    fn control_characters() {
        for (section, key) in [
            ("server", "host"),
            ("server", "username"),
            ("server", "password"),
            ("proxy", "host"),
            ("proxy", "username"),
            ("proxy", "password"),
            ("folders", "parent"),
            ("folders", "destination"),
            ("folders", "staging"),
        ] {
            assert_eq!(
                error_of(&format!("[{section}]\n{key} = \"a\\nb\"")),
                format!("{section}.{key}: must not hold control characters")
            );
        }
    }

    #[test]
    fn has_server() {
        let mut config = Config::default();
        assert!(!config.has_server());
        config.server.host = "h".into();
        assert!(!config.has_server());
        config.server.username = "u".into();
        assert!(!config.has_server());
        config.server.password = "p".into();
        assert!(config.has_server());
        config.server.host.clear();
        assert!(!config.has_server());
    }

    #[test]
    fn a_wrong_type_does_not_quote_the_value() {
        for (text, expected) in [
            ("[server]\npassword = 4711", "line 2: expected a string"),
            ("[proxy]\n\npassword = 4711.5", "line 3: expected a string"),
            ("[server]\nport = \"4711\"", "line 2: expected a number"),
            (
                "[server]\nport = \"4711, expected 4711\"",
                "line 2: expected a number",
            ),
            ("[post]\ngroups = \"4711\"", "line 2: expected a list"),
            ("server = \"4711\"", "line 1: expected a table"),
            (
                "[server]\nport = 47114711471147114711",
                "line 2: expected a number",
            ),
        ] {
            assert_eq!(error_of(text), expected, "{text}");
        }
    }

    #[test]
    fn plain_words() {
        assert_eq!(
            plain("unknown variant `4711`, expected `a` or `b`"),
            "wrong value"
        );
        assert_eq!(plain("invalid value: integer `4711`"), "wrong value");
        assert_eq!(plain("duplicate key"), "duplicate key");
    }

    #[test]
    fn debug_hides_the_passwords() {
        let mut config = full();
        config.server.password = "s3cret-server".into();
        config.proxy.password = "s3cret-proxy".into();
        let server = format!("{:?}", config.server);
        assert!(!server.contains("s3cret"), "{server}");
        assert!(server.contains("password: \"***\""), "{server}");
        assert!(server.contains("news.example.com"), "{server}");
        let proxy = format!("{:?}", config.proxy);
        assert!(!proxy.contains("s3cret"), "{proxy}");
        assert!(proxy.contains("password: \"***\""), "{proxy}");
        assert!(!format!("{config:?}").contains("s3cret"));
    }

    #[cfg(unix)]
    #[test]
    fn a_config_others_can_read_is_closed_to_them() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        for open in [0o644, 0o640, 0o604, 0o666] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(open)).unwrap();
            load(&path).unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{open:o}");
        }
    }
}
