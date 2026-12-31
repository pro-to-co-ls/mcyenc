//! The whole program but `main`: keys go in, and a test looks at the screen,
//! at the files and at the fake news server.

mod common;

use std::collections::HashSet;
use std::fs;
use std::io;
use std::net::SocketAddr;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use common::nntp::{ALWAYS, FakeNntp, FakeServer, LOGIN_REFUSED, PASSWORD, Point, USER};
use crossterm::event::{Event as TerminalEvent, KeyCode, KeyEvent, KeyModifiers};
use futures_util::stream;
use mcyenc::config::{self, Config};
use mcyenc::dirs::Dirs;
use mcyenc::events::Summary;
use mcyenc::log::Log;
use mcyenc::nntp::Timing;
use mcyenc::ui::drive::{Deps, DriveError, drive, exit_status, keys};
use nzb_rs::Nzb;
use ratatui::Terminal;
use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use tempfile::TempDir;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use tokio::time::sleep;

/// The smallest article the settings allow.
const ARTICLE: u64 = 100_000;

/// What a run says that was asked to stop.
const CONTINUES: &str = "continues at the next start";

/// Longer than an answer that a test holds back takes to come.
const LATE: Duration = Duration::from_millis(100);

/// Limits no passing test comes near, and waits of milliseconds.
fn timing() -> Timing {
    Timing {
        connect: Duration::from_secs(5),
        answer: Duration::from_secs(5),
        retry_first: Duration::from_millis(1),
        retry_max: Duration::from_millis(5),
        stall: Duration::from_secs(10),
        check_wait: Duration::from_millis(10),
        recheck: Duration::from_millis(5),
        sync: Duration::from_millis(200),
    }
}

/// A terminal a test looks at while the program draws on it.
#[derive(Clone)]
struct Screen(Arc<Mutex<Shown>>);

struct Shown {
    backend: TestBackend,
    draws: usize,
    is_gone: bool,
}

impl Screen {
    fn new() -> Screen {
        Screen(Arc::new(Mutex::new(Shown {
            // Wide enough for any temporary folder.
            backend: TestBackend::new(200, 30),
            draws: 0,
            is_gone: false,
        })))
    }

    fn shown(&self) -> MutexGuard<'_, Shown> {
        self.0.lock().expect("the screen")
    }

    /// Its rows.
    fn text(&self) -> String {
        let shown = self.shown();
        let buffer = shown.backend.buffer();
        let rows = buffer.content().chunks(buffer.area.width.into());
        let text = |row: &[Cell]| row.iter().map(Cell::symbol).collect::<String>();
        let rows = rows.map(|row| text(row).trim_end().to_owned());
        rows.collect::<Vec<_>>().join("\n")
    }

    fn draws(&self) -> usize {
        self.shown().draws
    }

    /// From now on nothing can be drawn.
    fn take_away(&self) {
        self.shown().is_gone = true;
    }
}

/// What a `TestBackend` does, which never fails.
macro_rules! done {
    ($result:expr) => {{
        let Ok(value) = $result;
        Ok(value)
    }};
}

impl Backend for Screen {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        done!(self.shown().backend.draw(content))
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        done!(self.shown().backend.hide_cursor())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        done!(self.shown().backend.show_cursor())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        done!(self.shown().backend.get_cursor_position())
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        done!(self.shown().backend.set_cursor_position(position))
    }

    fn clear(&mut self) -> io::Result<()> {
        done!(self.shown().backend.clear())
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        done!(self.shown().backend.clear_region(clear_type))
    }

    fn size(&self) -> io::Result<Size> {
        done!(self.shown().backend.size())
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        done!(self.shown().backend.window_size())
    }

    /// Once for every draw.
    fn flush(&mut self) -> io::Result<()> {
        let mut shown = self.shown();
        shown.draws += 1;
        if shown.is_gone {
            return Err(io::Error::other("gone"));
        }
        Ok(())
    }
}

/// The folders of a user and a news server.
struct Bench {
    /// Holds all the others, and is removed with the bench.
    _dir: TempDir,
    /// Its path as the disk spells it, which is how typed folders are saved.
    root: PathBuf,
    fake: FakeServer,
    /// With the login the server takes.
    config: Config,
    dirs: Dirs,
    timing: Timing,
}

impl Bench {
    async fn new() -> Bench {
        let fake = FakeServer::new();
        let addr = FakeNntp::start(fake.clone()).await;
        let dir = tempfile::tempdir().expect("a folder");
        let root = common::on_disk(dir.path());
        let at = |name: &str| root.join(name);
        Bench {
            dirs: Dirs {
                config: at("config"),
                state: at("state"),
                staging: at("default staging"),
            },
            _dir: dir,
            root,
            fake,
            config: config(addr),
            timing: timing(),
        }
    }

    /// With a post of more than 30 articles and settings that hold the
    /// folders: Enter starts the upload.
    async fn with_movie() -> Bench {
        let mut bench = Bench::new().await;
        bench.write("media/Movie A/movie.mkv", 3_000_000);
        bench.config.folders = config::Folders {
            parent: bench.text("media"),
            destination: bench.text("nzb"),
            staging: bench.text("staging"),
        };
        bench.save_config();
        bench
    }

    fn at(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// A path as a user types it.
    fn text(&self, name: &str) -> String {
        self.at(name).display().to_string()
    }

    fn write(&self, name: &str, size: usize) {
        let file = self.at(name);
        fs::create_dir_all(file.parent().expect("its folder")).expect("its folder");
        fs::write(file, noise(size)).expect("a file");
    }

    fn config_file(&self) -> PathBuf {
        self.dirs.config.join("config.toml")
    }

    fn save_config(&self) {
        config::save(&self.config_file(), &self.config).expect("settings");
    }

    /// What the settings file holds now.
    fn saved(&self) -> Option<Config> {
        config::load(&self.config_file()).expect("settings")
    }

    /// Puts a file where the folder of the settings is.
    fn block_config(&self) {
        let folder = self.at("config");
        // It may not be there yet.
        let _ = fs::remove_dir_all(&folder);
        fs::write(folder, "").expect("a file in the way");
    }

    /// The lines of the log without their times.
    fn logged(&self) -> Vec<String> {
        let text = fs::read_to_string(self.at("state/mcyenc.log")).expect("the log");
        let after_time = |line: &str| line.split_once(' ').expect("a time").1.to_owned();
        text.lines().map(after_time).collect()
    }

    /// The NZBs in the destination folder.
    fn nzbs(&self) -> Vec<String> {
        let entries = fs::read_dir(self.at("nzb")).into_iter().flatten();
        let files = entries.map(|entry| entry.expect("an entry").path());
        let is_nzb = |file: &PathBuf| file.extension().is_some_and(|kind| kind == "nzb");
        let read = |file: PathBuf| fs::read_to_string(file).expect("an NZB");
        files.filter(is_nzb).map(read).collect()
    }

    /// Starts the program.
    fn start(&self) -> Session {
        let deps = Deps {
            dirs: self.dirs.clone(),
            home: Some(self.root.clone()),
            tls: self.fake.tls(),
            timing: self.timing,
            log: Log::open(&self.dirs.state).expect("a log"),
        };
        let screen = Screen::new();
        let (send, mut sent) = unbounded_channel();
        let keys = keys(stream::poll_fn(move |context| sent.poll_recv(context)));
        let mut terminal = Terminal::new(screen.clone()).expect("a terminal");
        let driving = tokio::spawn(async move { drive(&mut terminal, keys, deps).await });
        Session {
            screen,
            keys: send,
            driving,
        }
    }
}

/// The program while it runs, and somebody in front of it.
struct Session {
    screen: Screen,
    keys: UnboundedSender<io::Result<TerminalEvent>>,
    driving: JoinHandle<Result<Option<Summary>, DriveError>>,
}

impl Session {
    fn send(&self, event: TerminalEvent) {
        self.keys.send(Ok(event)).expect("a program that runs");
    }

    fn press(&self, code: KeyCode) {
        self.send(TerminalEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    fn control(&self, letter: char) {
        let key = KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL);
        self.send(TerminalEvent::Key(key));
    }

    /// Types `text` over what the field holds.
    fn fill(&self, text: &str) {
        self.control('u');
        for letter in text.chars() {
            self.press(KeyCode::Char(letter));
        }
    }

    /// Fills the fields from the one with the cursor on.
    fn fill_all<const N: usize>(&self, texts: [&str; N]) {
        for text in texts {
            self.fill(text);
            self.press(KeyCode::Down);
        }
    }

    /// Fills an empty server screen and presses Enter.
    fn log_in(&self, server: &config::Server, password: &str) {
        let port = server.port.to_string();
        self.fill_all([&server.host, &port, &server.username, password]);
        self.press(KeyCode::Enter);
    }

    /// Waits until the screen shows this text.
    async fn sees(&self, text: &str) {
        let is_shown = || self.screen.text().contains(text);
        let shown = until(is_shown).await;
        assert!(shown, "{text:?} is not in\n{}", self.screen.text());
    }

    fn assert_hides(&self, text: &str) {
        let screen = self.screen.text();
        assert!(!screen.contains(text), "{text:?} is in\n{screen}");
    }

    /// Waits until the program ends by itself.
    async fn ends(self) -> Result<Option<Summary>, DriveError> {
        let limit = Duration::from_secs(30);
        let ended = tokio::time::timeout(limit, self.driving).await;
        ended.expect("a program that ends").expect("no panic")
    }

    async fn summary(self) -> Summary {
        self.ends().await.expect("no error").expect("a run")
    }

    async fn error(self) -> String {
        self.ends().await.expect_err("an error").to_string()
    }
}

/// Whether it becomes true before long.
async fn until(is_so: impl Fn() -> bool) -> bool {
    let started = Instant::now();
    while !is_so() {
        if started.elapsed() > Duration::from_secs(10) {
            return false;
        }
        sleep(Duration::from_millis(2)).await;
    }
    true
}

fn config(addr: SocketAddr) -> Config {
    let mut config = Config::default();
    config.server.host = addr.ip().to_string();
    config.server.port = addr.port();
    config.server.username = USER.to_owned();
    config.server.password = PASSWORD.to_owned();
    config.server.connections = 2;
    config.post.article_size = ARTICLE;
    config
}

/// Bytes with no pattern.
fn noise(size: usize) -> Vec<u8> {
    let mut state = 1_u32;
    let mut next = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    };
    (0..size).map(|_| next()).collect()
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    let found = fs::metadata(path).expect("a file or a folder");
    found.permissions().mode() & 0o777
}

/// The draws that time alone brings: one every 100 ms.
fn ticks(since: Instant) -> usize {
    since.elapsed().as_millis() as usize / 100
}

fn uploaded(uploaded: u64) -> Summary {
    Summary {
        uploaded,
        ..Summary::default()
    }
}

fn stopped() -> Summary {
    Summary {
        stopped: Some(CONTINUES.to_owned()),
        ..Summary::default()
    }
}

#[tokio::test]
async fn first_start() {
    let bench = Bench::new().await;
    let session = bench.start();
    session.sees("News server").await;
    let server = &bench.config.server;
    session.log_in(server, PASSWORD);
    session.sees("Parent folder").await;
    assert_eq!(bench.fake.logins(), 1);
    let expected = Config {
        server: config::Server {
            connections: 10,
            ..server.clone()
        },
        ..Config::default()
    };
    // Before it is loaded: that would take it from the others too.
    #[cfg(unix)]
    assert_eq!(mode(&bench.config_file()), 0o600);
    assert_eq!(bench.saved(), Some(expected));
    let default_staging = bench.text("default staging");
    session.sees(&default_staging).await;
}

#[tokio::test]
async fn refused_login_is_not_saved() {
    let bench = Bench::new().await;
    let session = bench.start();
    session.log_in(&bench.config.server, "wrong");
    let refused = format!("Login refused: {LOGIN_REFUSED}");
    session.sees(&refused).await;
    assert_eq!(bench.saved(), None);
    assert_eq!(bench.logged(), [refused]);

    // The form is still filled, with the cursor behind the password.
    session.press(KeyCode::Up);
    session.fill(PASSWORD);
    session.press(KeyCode::Enter);
    session.sees("Parent folder").await;
    let saved = bench.saved().expect("settings");
    assert_eq!(saved.server.password, PASSWORD);
}

#[tokio::test]
async fn saved_login() {
    let mut bench = Bench::new().await;
    bench.config.folders.parent = "/media/out".to_owned();
    bench.save_config();
    let session = bench.start();
    session.sees("Parent folder   /media/out").await;
    assert!(until(|| bench.fake.logins() == 1).await);
    sleep(LATE).await;
    session.sees("Parent folder   /media/out").await;
    assert_eq!(bench.saved().as_ref(), Some(&bench.config));
    assert!(bench.logged().is_empty());
}

#[tokio::test]
async fn saved_login_refused() {
    let bench = Bench::new().await;
    bench.save_config();
    bench.fake.set_account(USER, "changed");
    let session = bench.start();
    session.sees("News server").await;
    let port = format!("Port            {}", bench.config.server.port);
    for text in [
        "Host            127.0.0.1",
        &port,
        "Username        user",
        "Password        ••••••",
        "Connections     2",
        &format!("Login refused: {LOGIN_REFUSED}"),
    ] {
        session.sees(text).await;
    }
    assert_eq!(bench.logged(), [format!("Login refused: {LOGIN_REFUSED}")]);
    session.press(KeyCode::Esc);
    assert_eq!(session.ends().await.expect("no error"), None);
}

/// The answer comes after Esc: neither the screen nor the file change.
#[tokio::test]
async fn a_login_left_behind() {
    let bench = Bench::new().await;
    bench.save_config();
    bench.fake.set_account("other", PASSWORD);
    let session = bench.start();
    assert!(until(|| bench.fake.logins() == 1).await);

    bench.fake.slow_at(Point::Greeting, 1, LATE);
    session.press(KeyCode::F(2));
    session.press(KeyCode::Down);
    session.press(KeyCode::Down);
    session.fill("other");
    session.press(KeyCode::Enter);
    session.sees("Checking login").await;
    session.press(KeyCode::Esc);
    session.sees("Parent folder").await;
    // Whatever is written from now on is seen.
    fs::remove_file(bench.config_file()).expect("the settings");
    sleep(2 * LATE).await;
    session.assert_hides("News server");
    assert_eq!(bench.saved(), None);

    // Nor does it answer for the login after it.
    bench.fake.slow_at(Point::Greeting, 1, LATE);
    session.press(KeyCode::F(2));
    session.press(KeyCode::Enter);
    session.sees("Checking login").await;
    session.press(KeyCode::Esc);
    session.press(KeyCode::F(2));
    session.fill_all(["127.0.0.1", &bench.config.server.port.to_string(), "nobody"]);
    session.press(KeyCode::Enter);
    session
        .sees(&format!("Login refused: {LOGIN_REFUSED}"))
        .await;
    sleep(2 * LATE).await;
    session.sees("Username        nobody").await;
    assert_eq!(bench.saved(), None);
}

/// The limit is the one that was handed in, not the 30 seconds of a real
/// start.
#[tokio::test]
async fn a_login_without_an_answer() {
    let mut bench = Bench::new().await;
    bench.timing.connect = LATE;
    bench.save_config();
    bench.fake.hang_at(Point::Greeting, 1);
    let session = bench.start();
    let error = "127.0.0.1: no answer from the server";
    session.sees(error).await;
    session.assert_hides("refused");
    assert_eq!(bench.logged(), [error]);
}

/// The saved login is refused when its screen is gone: what is typed on the
/// server screen by then stays.
#[tokio::test]
async fn saved_login_left_behind() {
    let bench = Bench::new().await;
    bench.save_config();
    bench.fake.refuse_logins(1);
    bench.fake.slow_at(Point::Greeting, 1, LATE);
    let session = bench.start();
    assert!(until(|| bench.fake.accepted() == 1).await);
    session.press(KeyCode::F(2));
    session.fill("news.example.org");
    session.sees("Host            news.example.org").await;
    sleep(2 * LATE).await;
    session.sees("Host            news.example.org").await;
    session.assert_hides("Login refused");
}

/// The same, after Enter on the folders screen. The run says itself what its
/// own logins are told.
#[tokio::test]
async fn saved_login_refused_after_the_start() {
    let bench = Bench::with_movie().await;
    bench.fake.refuse_logins(ALWAYS);
    bench.fake.slow_at(Point::Greeting, 1, LATE);
    let session = bench.start();
    assert!(until(|| bench.fake.accepted() == 1).await);
    session.press(KeyCode::Enter);
    session.sees("Server not answering").await;
    sleep(2 * LATE).await;
    session.assert_hides("News server");
    session.sees(LOGIN_REFUSED).await;
    session.press(KeyCode::Char('q'));
    assert_eq!(session.summary().await, stopped());
}

#[tokio::test]
async fn uploads() {
    let bench = Bench::new().await;
    bench.write("media/Movie A/movie.mkv", 10_000);
    bench.save_config();
    let session = bench.start();
    session.sees("Parent folder").await;
    // The home folder stands for `~`.
    session.fill_all(["~/media", &bench.text("nzb"), &bench.text("staging")]);
    let started = Instant::now();
    session.press(KeyCode::Enter);
    assert_eq!(session.summary().await, uploaded(1));
    // The wait before the check is the one that was handed in.
    assert!(started.elapsed() < Timing::default().check_wait);
    let done = fs::read_to_string(bench.at("state/done.jsonl"));
    assert_eq!(done.expect("the list").lines().count(), 1);

    let nzbs = bench.nzbs();
    assert_eq!(nzbs.len(), 1);
    let nzb = Nzb::parse(&nzbs[0]).expect("an NZB");
    assert_eq!(nzb.meta.title.as_deref(), Some("Movie A"));
    let mut expected = bench.config.clone();
    expected.folders = config::Folders {
        parent: bench.text("media"),
        destination: bench.text("nzb"),
        staging: bench.text("staging"),
    };
    assert_eq!(bench.saved(), Some(expected));
    let last = "summary: 1 uploaded, 0 failed, 0 already uploaded";
    assert_eq!(bench.logged().last().map(String::as_str), Some(last));
    let staging = fs::read_dir(bench.at("staging")).expect("the staging folder");
    assert_eq!(staging.count(), 0);
}

/// A disk can open a folder under two spellings of its name: the ä as one
/// letter, or as an a and the dots over it. What was uploaded is known from
/// the folder above, whichever one its parent was typed in.
#[tokio::test]
async fn a_parent_in_another_spelling() {
    let (one, other) = ("M\u{e4}rchen", "Ma\u{308}rchen");
    for (made, other) in [(one, other), (other, one)] {
        let bench = Bench::new().await;
        bench.write(&format!("media/{made}/Movie A/movie.mkv"), 10_000);
        bench.save_config();
        let typed = format!("media/{other}");
        // To a disk that keeps the two apart, the other one is no folder.
        let is_same = bench.at(&typed).exists();
        let typed = if is_same {
            typed
        } else {
            format!("media/{made}")
        };
        let already = Summary {
            already: 1,
            ..Summary::default()
        };
        for (parent, expected) in [(typed.as_str(), uploaded(1)), ("media", already)] {
            let session = bench.start();
            session.sees("Parent folder").await;
            let folders = [parent, "nzb", "staging"].map(|name| bench.text(name));
            session.fill_all(folders.each_ref().map(String::as_str));
            session.press(KeyCode::Enter);
            assert_eq!(session.summary().await, expected);
        }
    }
}

/// The program's own folders are left out of a post, however the environment
/// spells them.
#[tokio::test]
async fn own_folders_in_another_spelling() {
    let mut bench = Bench::with_movie().await;
    bench.write("media/notes.txt", 100);
    fs::create_dir(bench.at("media/x")).expect("a folder");
    bench.dirs.config = bench.at("media/x/../config");
    bench.dirs.state = bench.at("media/x/../state");
    bench.save_config();
    let session = bench.start();
    session.sees("Parent folder").await;
    session.press(KeyCode::Enter);
    assert_eq!(session.summary().await, uploaded(1));
    let is_list = |file: &PathBuf| file.extension().is_some_and(|kind| kind == "txt");
    let files = fs::read_dir(bench.at("nzb")).expect("the NZB folder");
    let mut files = files.map(|entry| entry.expect("an entry").path());
    let list = fs::read_to_string(files.find(is_list).expect("the path list"));
    let list = list.expect("the path list");
    let names: Vec<&str> = list
        .lines()
        .filter_map(|line| line.rsplit(['/', '\\']).next())
        .collect();
    assert_eq!(names, ["movie.mkv", "notes.txt"]);
}

#[tokio::test]
async fn q_stops() {
    let bench = Bench::with_movie().await;
    bench.fake.slow_at(Point::Stored, ALWAYS, LATE);
    let session = bench.start();
    session.sees("Parent folder").await;
    session.press(KeyCode::Enter);
    assert!(until(|| bench.fake.posted().len() >= 4).await);
    session.sees("Uploading").await;
    session.press(KeyCode::Char('q'));
    // The run gets the answers to the articles it is sending.
    session.sees("Stopping").await;
    assert_eq!(session.summary().await, stopped());
    assert!(bench.nzbs().is_empty());
    let before = bench.fake.posted().len();

    bench.fake.slow_at(Point::Stored, 0, LATE);
    let session = bench.start();
    session.sees("Parent folder").await;
    session.press(KeyCode::Enter);
    assert_eq!(session.summary().await, uploaded(1));
    let posted = bench.fake.posted();
    let ids: HashSet<&String> = posted.iter().collect();
    let nzb = Nzb::parse(&bench.nzbs()[0]).expect("an NZB");
    let segments: usize = nzb.files.iter().map(|file| file.segments.len()).sum();
    assert_eq!((posted.len(), ids.len()), (segments, segments));
    assert!(before < segments, "{before} of {segments}");
}

#[tokio::test]
async fn esc_quits() {
    let bench = Bench::new().await;
    let session = bench.start();
    session.sees("News server").await;
    session.press(KeyCode::Esc);
    assert_eq!(session.ends().await.expect("no error"), None);

    bench.save_config();
    let session = bench.start();
    session.sees("Parent folder").await;
    session.press(KeyCode::Esc);
    assert_eq!(session.ends().await.expect("no error"), None);
    assert!(bench.fake.posted().is_empty());
}

/// Nobody can press a key any more, so the program does not wait for one.
#[tokio::test]
async fn a_terminal_that_cannot_be_read() {
    let bench = Bench::with_movie().await;
    bench.fake.slow_at(Point::Stored, ALWAYS, LATE);
    let session = bench.start();
    session.sees("Parent folder").await;
    session.press(KeyCode::Enter);
    assert!(until(|| bench.fake.posted().len() >= 4).await);
    let error = io::Error::other("gone");
    session.keys.send(Err(error)).expect("a program that runs");
    assert_eq!(session.summary().await, stopped());

    let session = bench.start();
    session.sees("Parent folder").await;
    let error = io::Error::other("gone");
    session.keys.send(Err(error)).expect("a program that runs");
    assert_eq!(session.ends().await.expect("no error"), None);
}

#[tokio::test]
async fn broken_config() {
    let bench = Bench::new().await;
    fs::create_dir(bench.at("config")).expect("a folder");
    let file = bench.config_file();
    for (text, wrong) in [
        ("[server]\nhost = \"h\"\nport = \n", "line 3: "),
        ("[server]\nport = 0\n", "server.port: must be 1 to 65535"),
    ] {
        fs::write(&file, text).expect("settings");
        let error = bench.start().error().await;
        let expected = format!("{}: {wrong}", file.display());
        assert!(error.starts_with(&expected), "{error}");
    }
    assert_eq!(bench.fake.accepted(), 0);
}

/// The error names the file once.
#[tokio::test]
async fn config_that_cannot_be_read() {
    let bench = Bench::new().await;
    let file = bench.config_file();
    fs::create_dir_all(&file).expect("a folder in its place");
    let error = bench.start().error().await;
    let named = file.display().to_string();
    assert!(error.starts_with(&format!("{named}: ")), "{error}");
    assert_eq!(error.matches(&named).count(), 1, "{error}");
}

#[tokio::test]
async fn config_that_cannot_be_written() {
    let bench = Bench::with_movie().await;
    let session = bench.start();
    session.sees("Parent folder").await;
    assert!(until(|| bench.fake.logins() == 1).await);
    bench.block_config();
    session.press(KeyCode::Enter);
    let named = format!("{}: ", bench.config_file().display());
    let error = session.error().await;
    assert!(error.starts_with(&named), "{error}");
    // Nothing was started.
    assert_eq!(bench.fake.accepted(), 1);
    assert!(bench.logged().is_empty());
}

#[tokio::test]
async fn login_that_cannot_be_saved() {
    let bench = Bench::new().await;
    let session = bench.start();
    session.sees("News server").await;
    bench.block_config();
    session.log_in(&bench.config.server, PASSWORD);
    let named = format!("{}: ", bench.config_file().display());
    let error = session.error().await;
    assert!(error.starts_with(&named), "{error}");
}

#[tokio::test]
async fn a_terminal_that_cannot_be_drawn_on() {
    let bench = Bench::with_movie().await;
    bench.fake.slow_at(Point::Stored, ALWAYS, LATE);
    let session = bench.start();
    session.sees("Parent folder").await;
    session.press(KeyCode::Enter);
    assert!(until(|| bench.fake.posted().len() >= 4).await);
    session.screen.take_away();
    assert_eq!(session.error().await, "terminal: gone");
    // The run was over by then: what was being sent has its answer, and the
    // journal is on the disk.
    let ended = format!("stopped: {CONTINUES}");
    assert!(bench.logged().contains(&ended), "{:?}", bench.logged());
    assert!(bench.nzbs().is_empty());
}

/// A run sends events by the thousand. They change what the next draw shows
/// and never ask for one.
#[tokio::test]
async fn events_do_not_draw() {
    let bench = Bench::with_movie().await;
    let session = bench.start();
    session.sees("Parent folder").await;
    let screen = session.screen.clone();
    let (before, started) = (screen.draws(), Instant::now());
    session.press(KeyCode::Enter);
    assert_eq!(session.summary().await, uploaded(1));
    let draws = screen.draws() - before;
    // One for the key and one for the login it may have crossed.
    let most = 2 + ticks(started);
    assert!(draws <= most, "{draws} draws, {most} at most");
    assert!(bench.fake.posted().len() > 30);
}

/// A pasted path comes as one key for every letter.
#[tokio::test]
async fn a_paste_is_drawn_once() {
    let bench = Bench::new().await;
    let session = bench.start();
    session.sees("News server").await;
    let (before, started) = (session.screen.draws(), Instant::now());
    let pasted = "x".repeat(120);
    session.fill(&pasted);
    session.sees(&pasted).await;
    let draws = session.screen.draws() - before;
    // Tokio may hand the keys over in two parts.
    let most = 2 + ticks(started);
    assert!(draws <= most, "{draws} draws, {most} at most");
}

#[tokio::test]
async fn a_resize_is_drawn() {
    let bench = Bench::new().await;
    let session = bench.start();
    session.sees("News server").await;
    session.screen.shown().backend.resize(60, 20);
    session.send(TerminalEvent::Resize(60, 20));
    session.sees(&format!("└{}┘", "─".repeat(58))).await;
}

#[test]
fn exit_statuses() {
    let failed = Summary {
        failed: vec![mcyenc::events::Failure {
            path: "/media/out/Clip".into(),
            reason: "cannot be read".to_owned(),
        }],
        ..uploaded(1)
    };
    assert_eq!(exit_status(None), 0);
    assert_eq!(exit_status(Some(&uploaded(1))), 0);
    assert_eq!(exit_status(Some(&failed)), 1);
    assert_eq!(exit_status(Some(&stopped())), 1);
}
