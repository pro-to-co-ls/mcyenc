//! Whole runs over folders on disk, against the fake news server.

mod common;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use common::download::{fetch, repair, unpack};
use common::nntp::{ALWAYS, FakeNntp, FakeServer, LOGIN_REFUSED, NAME, PASSWORD, Point, USER};
use common::socks::{FakeSocks, Target};
use mcyenc::config::Config;
use mcyenc::events::{Event, Failure, Stage, Summary};
use mcyenc::log::Log;
use mcyenc::nntp::Timing;
use mcyenc::run::{self, Setup};
use mcyenc::state::Store;
use nzb_rs::Nzb;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const ARTICLE: u64 = 2_000;

/// Takes 3 volumes of 64 articles.
const LARGE: usize = 300_000;

/// More free space than any of these runs needs.
const PLENTY: u64 = 1 << 40;

/// What a run says that was asked to stop.
const CONTINUES: &str = "continues at the next start";

#[cfg(unix)]
const DENIED: &str = "Permission denied (os error 13)";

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
        // Every test waits for the same disk.
        sync: Duration::from_millis(200),
    }
}

/// The folders of a user, a news server, and the settings for both.
struct Bench {
    /// Holds all the others.
    dir: TempDir,
    parent: PathBuf,
    destination: PathBuf,
    staging: PathBuf,
    state: PathBuf,
    config_folder: PathBuf,
    fake: FakeServer,
    config: Config,
    timing: Timing,
    free: u64,
    log: Log,
}

/// What came of a run.
struct Ran {
    summary: Summary,
    events: Vec<Event>,
}

impl Bench {
    async fn new() -> Bench {
        let dir = tempfile::tempdir().expect("a folder");
        let at = |name: &str| dir.path().join(name);
        for name in ["media", "nzb"] {
            fs::create_dir(at(name)).expect("a folder of the user");
        }
        let fake = FakeServer::new();
        let addr = FakeNntp::start(fake.clone()).await;
        Bench {
            parent: at("media"),
            destination: at("nzb"),
            staging: at("staging"),
            state: at("state"),
            config_folder: at("config"),
            dir,
            config: config(addr),
            fake,
            timing: timing(),
            free: PLENTY,
            log: Log::discard(),
        }
    }

    /// A tree of 4 posts.
    async fn with_tree() -> Bench {
        let bench = Bench::new().await;
        bench.write("Movie A/movie.mkv", LARGE);
        bench.write("Movie A/.DS_Store", 10);
        bench.write("Movie B/movie.mkv", 9_000);
        bench.write("Movie B/Subs/en.srt", 100);
        bench.write("Show/Season 1/e01.mkv", 5_000);
        bench.write("Show/Season 2/e01.mkv", 2_000);
        bench
    }

    /// One post of more than 150 articles.
    async fn with_movie() -> Bench {
        let bench = Bench::new().await;
        bench.write("Movie A/movie.mkv", LARGE);
        bench
    }

    /// Writes a file below the parent folder.
    fn write(&self, path: &str, size: usize) {
        let file = self.media(path);
        fs::create_dir_all(file.parent().expect("its folder")).expect("its folder");
        fs::write(file, noise(size)).expect("a file");
    }

    /// A path below the parent folder, with the separators of this system.
    fn media(&self, path: &str) -> PathBuf {
        let path = self.dir.path().join("media").join(path);
        path.components().collect()
    }

    /// Has every run from now on write its log.
    fn keep_log(&mut self) {
        self.log = Log::open(&self.state).expect("a log");
    }

    /// The lines of the log without their times.
    fn logged(&self) -> Vec<String> {
        let text = fs::read_to_string(self.state.join("mcyenc.log")).expect("the log");
        let after_time = |line: &str| line.split_once(' ').expect("a time").1.to_owned();
        text.lines().map(after_time).collect()
    }

    /// How many lines of the log say that articles are left on the server.
    fn left_behind(&self) -> usize {
        let lines = self.logged();
        let left = lines.iter().filter(|line| line.starts_with("articles of "));
        left.count()
    }

    /// What a run says that does not find the staging folder of a post.
    fn staging_away(&self) -> String {
        format!("staging folder not there: {}", self.staging.display())
    }

    fn setup(&self) -> Setup {
        let free = self.free;
        Setup {
            config: self.config.clone(),
            parent: self.parent.clone(),
            destination: self.destination.clone(),
            staging: self.staging.clone(),
            state: self.state.clone(),
            config_folder: self.config_folder.clone(),
            tls: self.fake.tls(),
            timing: self.timing,
            free_space: Arc::new(move |dir| fs::metadata(dir).map(|_| free)),
            log: self.log.clone(),
        }
    }

    async fn run(&self) -> Ran {
        self.watched(|_, _| {}).await
    }

    /// Runs with somebody who sees every event as it is sent, and can stop
    /// the run.
    async fn watched(
        &self,
        watch: impl Fn(&Event, &CancellationToken) + Send + Sync + 'static,
    ) -> Ran {
        let events = Arc::new(Mutex::new(Vec::new()));
        let stop = CancellationToken::new();
        let report = {
            let (events, stop) = (events.clone(), stop.clone());
            move |event| {
                watch(&event, &stop);
                events.lock().expect("the events").push(event);
            }
        };
        // As the program does: on a task that may move between threads.
        let running = tokio::spawn(run::run(self.setup(), Arc::new(report), stop));
        let limit = Duration::from_secs(60);
        let ended = tokio::time::timeout(limit, running).await;
        let summary = ended.expect("a run that ends").expect("no panic");
        let events = std::mem::take(&mut *events.lock().expect("the events"));
        assert_eq!(events.last(), Some(&Event::Finished(summary.clone())));
        Ran { summary, events }
    }

    /// Stops the run at event number `number` of a kind.
    async fn stopped_at(
        &self,
        number: usize,
        is_it: impl Fn(&Event) -> bool + Send + Sync + 'static,
    ) -> Ran {
        let seen = AtomicUsize::new(0);
        self.watched(move |event, stop| {
            if is_it(event) && seen.fetch_add(1, Ordering::Relaxed) + 1 == number {
                stop.cancel();
            }
        })
        .await
    }

    /// Uploads the one post, and then puts its record, its journal and its
    /// staging files back as they were when the server had all of it. Gives
    /// its hash.
    async fn back_to_checked(&self) -> String {
        let now = [self.state.join("posts"), self.staging.clone()];
        let then = ["a", "b"].map(|name| self.dir.path().join(name));
        let (from, to) = (now.clone(), then.clone());
        let ran = self
            .watched(move |event, _| {
                if is_checked(event) {
                    copy_folder(&from[0], &to[0]);
                    copy_folder(&from[1], &to[1]);
                }
            })
            .await;
        for (then, now) in then.iter().zip(&now) {
            fs::remove_dir_all(now).expect("the folder after the run");
            fs::rename(then, now).expect("the folder before the crash");
        }
        ran.done().remove(0).1
    }

    /// Everything on disk, to see whether a run changed any of it.
    fn on_disk(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        contents(self.dir.path())
    }

    /// The hashes of the posts in progress.
    fn in_progress(&self) -> Vec<String> {
        let names = names(&self.state.join("posts"));
        let hashes = names.iter().filter_map(|name| name.strip_suffix(".json"));
        hashes.map(str::to_owned).collect()
    }

    /// The one post in progress: its hash and its record.
    fn record(&self) -> (String, Value) {
        let hashes = self.in_progress();
        assert_eq!(hashes.len(), 1, "one post in progress");
        let file = self.state.join(format!("posts/{}.json", hashes[0]));
        let text = fs::read_to_string(file).expect("its record");
        let record = serde_json::from_str(&text).expect("a record");
        (hashes[0].clone(), record)
    }

    /// Nothing is left of any post but what is meant to stay.
    fn assert_clean(&self) {
        assert!(names(&self.staging).is_empty(), "staging");
        assert!(names(&self.state.join("posts")).is_empty(), "posts");
    }

    fn nzb(&self, hash: &str) -> String {
        let file = self.destination.join(format!("{hash}.nzb"));
        fs::read_to_string(file).expect("an NZB")
    }

    /// The hashes the destination folder has files of this kind for.
    fn written(&self, kind: &str) -> Vec<String> {
        let names = names(&self.destination);
        let hashes = names.iter().filter_map(|name| name.strip_suffix(kind));
        hashes.map(str::to_owned).collect()
    }

    /// Downloads every post of a run by its NZB alone and compares it with
    /// its folder.
    fn assert_downloads(&self, ran: &Ran) {
        for (source, hash) in ran.done() {
            let fetched = tempfile::tempdir().expect("a folder");
            assert_eq!(fetch(&self.fake, &self.nzb(&hash), fetched.path()), 0);
            self.assert_unpacks(&source, &hash, fetched.path());
        }
    }

    /// Unpacks what was fetched with the password in the NZB.
    fn assert_unpacks(&self, source: &Path, hash: &str, fetched: &Path) {
        let nzb = Nzb::parse(self.nzb(hash)).expect("an NZB");
        let name = source.file_name().expect("a name").to_string_lossy();
        assert_eq!(nzb.meta.title.as_deref(), Some(&*name));
        let target = tempfile::tempdir().expect("a folder");
        if !unpack(fetched, &nzb.meta.passwords[0], target.path()) {
            return;
        }
        assert_eq!(names(target.path()), [&*name]);
        let (unpacked, expected) = (contents(&target.path().join(&*name)), contents(source));
        let paths = |tree: &BTreeMap<PathBuf, Vec<u8>>| tree.keys().cloned().collect::<Vec<_>>();
        assert_eq!(paths(&unpacked), paths(&expected));
        assert!(unpacked == expected, "the bytes of {}", source.display());
    }
}

impl Ran {
    /// The folders that were uploaded, and their hashes.
    fn done(&self) -> Vec<(PathBuf, String)> {
        let done = self.events.iter().filter_map(|event| match event {
            Event::PostDone { path, hash, .. } => Some((path.clone(), hash.clone())),
            _ => None,
        });
        done.collect()
    }

    /// The folders that were started, and their sizes.
    fn started(&self) -> Vec<(PathBuf, u64)> {
        let started = self.events.iter().filter_map(|event| match event {
            Event::PostStarted { path, bytes } => Some((path.clone(), *bytes)),
            _ => None,
        });
        started.collect()
    }

    /// What `Progress` said of a stage, as done and of.
    fn progress(&self, stage: Stage) -> Vec<(u64, u64)> {
        let progress = self.events.iter().filter_map(|event| match event {
            Event::Progress {
                stage: one,
                done,
                of,
            } if *one == stage => Some((*done, *of)),
            _ => None,
        });
        progress.collect()
    }

    /// Why it waited, each time.
    fn waited(&self) -> Vec<&str> {
        let waiting = self.events.iter().filter_map(|event| match event {
            Event::Waiting { reason, .. } => Some(reason.as_str()),
            _ => None,
        });
        waiting.collect()
    }

    /// The screen clears its bars when a post starts.
    fn assert_started_before_progress(&self) {
        let first = |is_it: fn(&Event) -> bool| self.events.iter().position(is_it);
        let started = first(|event| matches!(event, Event::PostStarted { .. }));
        let progress = first(|event| matches!(event, Event::Progress { .. }));
        assert!(started.is_some() && started < progress);
    }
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

/// Bytes with no pattern an archive could keep visible.
fn noise(size: usize) -> Vec<u8> {
    let mut state = size as u32;
    let mut next = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    };
    (0..size).map(|_| next()).collect()
}

/// What a folder holds, sorted. A folder that is not there holds nothing.
fn names(dir: &Path) -> Vec<String> {
    let entries = fs::read_dir(dir).into_iter().flatten();
    let name = |entry: std::io::Result<fs::DirEntry>| {
        let name = entry.expect("an entry").file_name();
        name.into_string().expect("a name in Unicode")
    };
    let mut names: Vec<String> = entries.map(name).collect();
    names.sort();
    names
}

/// Every file below a folder that belongs into a post.
fn contents(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for name in names(dir) {
        let path = dir.join(&name);
        if path.is_dir() {
            let below = contents(&path).into_iter();
            files.extend(below.map(|(file, bytes)| (Path::new(&name).join(file), bytes)));
        } else if name != ".DS_Store" {
            files.insert(name.into(), fs::read(path).expect("a file"));
        }
    }
    files
}

fn copy_folder(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("a folder for the copy");
    for name in names(from) {
        let (from, to) = (from.join(&name), to.join(&name));
        if from.is_dir() {
            copy_folder(&from, &to);
        } else {
            fs::copy(from, to).expect("a copy");
        }
    }
}

fn is_sent(event: &Event) -> bool {
    matches!(event, Event::Sent { .. })
}

fn is_done(event: &Event) -> bool {
    matches!(event, Event::PostDone { .. })
}

fn is_of(event: &Event, of: Stage) -> bool {
    matches!(event, Event::Progress { stage, .. } if *stage == of)
}

/// The server has every article of a post.
fn is_checked(event: &Event) -> bool {
    matches!(event, Event::Progress { stage: Stage::Checking, done, of } if done == of)
}

fn is_packing(event: &Event) -> bool {
    is_of(event, Stage::Packing)
}

fn uploaded(uploaded: u64, already: u64) -> Summary {
    Summary {
        uploaded,
        already,
        ..Summary::default()
    }
}

fn stopped(uploaded: u64, reason: &str) -> Summary {
    Summary {
        uploaded,
        stopped: Some(reason.to_owned()),
        ..Summary::default()
    }
}

/// Changes who may do what with a file or a folder.
#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("a change of mode");
}

#[tokio::test]
async fn whole_run() {
    let bench = Bench::with_tree().await;
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(4, 0));
    let sources: Vec<PathBuf> = ran.done().into_iter().map(|(source, _)| source).collect();
    let expected = ["Movie A", "Movie B", "Show/Season 1", "Show/Season 2"];
    assert_eq!(sources, expected.map(|path| bench.media(path)));
    assert_eq!(bench.written(".nzb").len(), 4);
    assert_eq!(bench.written(".txt"), bench.written(".nzb"));
    assert_eq!(names(&bench.destination).len(), 8);
    bench.assert_downloads(&ran);
    bench.assert_clean();
}

/// What the screen gets to see of a post.
#[tokio::test]
async fn events() {
    let bench = Bench::with_movie().await;
    let ran = bench.run().await;
    let (source, bytes) = (bench.media("Movie A"), LARGE as u64);
    assert_eq!(ran.started(), [(source.clone(), bytes)]);
    ran.assert_started_before_progress();
    let done = Event::PostDone {
        path: source,
        hash: bench.written(".nzb").remove(0),
        bytes,
    };
    assert!(ran.events.contains(&done));
    let packed = ran.progress(Stage::Packing);
    assert_eq!(packed.last(), Some(&(bytes, bytes)));
    // Each volume is read twice.
    let recovered = ran.progress(Stage::Recovery);
    let (at, of) = *recovered.last().expect("progress");
    assert_eq!(at, of);
    assert!((2 * bytes..2 * bytes + 2_000).contains(&of), "{of}");
    let articles = bench.fake.articles().len() as u64;
    for stage in [Stage::Uploading, Stage::Checking] {
        assert_eq!(ran.progress(stage).last(), Some(&(articles, articles)));
    }
    let connected = Event::Connections {
        connected: 2,
        of: 2,
    };
    assert!(ran.events.contains(&connected));
}

#[tokio::test]
async fn headers() {
    let bench = Bench::with_tree().await;
    bench.run().await;
    let articles = bench.fake.articles();
    assert!(articles.len() > 150);
    for article in articles {
        let names: Vec<&str> = article.headers.iter().map(|(name, _)| &**name).collect();
        assert_eq!(names, ["From", "Newsgroups", "Subject", "Message-ID"]);
        let values = article.headers.iter().map(|(_, value)| value.as_bytes());
        let texts: Vec<&[u8]> = values.chain([&article.body[..]]).collect();
        for hidden in [
            "mcyenc", "movie", "Movie", "en.srt", "e01.", "Season", "Show",
        ] {
            let has = |text: &&[u8]| {
                let mut places = text.windows(hidden.len());
                places.any(|place| place == hidden.as_bytes())
            };
            assert!(!texts.iter().any(has), "{hidden}");
        }
    }
}

#[tokio::test]
async fn txt_has_full_paths() {
    let bench = Bench::with_tree().await;
    let ran = bench.run().await;
    let (_, hash) = &ran.done()[1];
    let text = fs::read_to_string(bench.destination.join(format!("{hash}.txt")));
    let paths = ["Movie B/Subs/en.srt", "Movie B/movie.mkv"].map(|path| bench.media(path));
    let expected = format!("{}\n{}\n", paths[0].display(), paths[1].display());
    assert_eq!(text.expect("the path list"), expected);
}

#[tokio::test]
async fn repairs() {
    let bench = Bench::with_movie().await;
    let ran = bench.run().await;
    let (source, hash) = ran.done().remove(0);
    let nzb = Nzb::parse(bench.nzb(&hash)).expect("an NZB");
    for (file, segment) in [(0, 3), (1, 10)] {
        let id = &nzb.files[file].segments[segment].message_id;
        assert!(bench.fake.remove(id));
    }
    let fetched = tempfile::tempdir().expect("a folder");
    assert_eq!(fetch(&bench.fake, &bench.nzb(&hash), fetched.path()), 2);
    repair(fetched.path());
    bench.assert_unpacks(&source, &hash, fetched.path());
}

#[tokio::test]
async fn empty_and_odd() {
    let bench = Bench::new().await;
    bench.write("Empty/a", 0);
    bench.write("Empty/Sub/b", 0);
    // Windows has no files of the second name.
    let odd = if cfg!(windows) {
        "Müller's & Söhne"
    } else {
        "Müller's \"best\" & <rest>"
    };
    for file in ["日本語 фильм.mkv", "it's a & file, (1).txt", "Sub é/ü.srt"] {
        bench.write(&format!("{odd}/{file}"), 3_000);
    }
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(2, 0));
    assert_eq!(ran.done()[1].0, bench.media(odd));
    bench.assert_downloads(&ran);
}

#[tokio::test]
async fn skips_done() {
    let bench = Bench::with_tree().await;
    bench.run().await;
    let posted = bench.fake.posted().len();
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(0, 4));
    let skipped = ran.events.iter().filter(|event| **event == Event::Skipped);
    assert_eq!(skipped.count(), 4);
    assert!(ran.started().is_empty());
    assert_eq!(bench.fake.posted().len(), posted);
}

#[tokio::test]
async fn done_from_any_parent() {
    let mut bench = Bench::new().await;
    bench.write("Show/Season 1/e01.mkv", 5_000);
    bench.write("Show/Season 2/e01.mkv", 2_000);
    let season = bench.media("Show/Season 1");
    let above = std::mem::replace(&mut bench.parent, season);
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    assert_eq!(ran.done()[0].0, bench.media("Show/Season 1"));
    bench.parent = above;
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 1));
    assert_eq!(ran.done()[0].0, bench.media("Show/Season 2"));
    // Uploaded from above, and then the parent itself.
    bench.parent = bench.media("Show/Season 2");
    assert_eq!(bench.run().await.summary, uploaded(0, 1));
}

#[tokio::test]
async fn continues() {
    let bench = Bench::with_movie().await;
    let first = bench.stopped_at(90, is_sent).await;
    assert_eq!(first.summary, stopped(0, CONTINUES));
    assert!(first.done().is_empty());
    let before = bench.fake.posted().len();
    assert!((90..=92).contains(&before), "{before}");
    let (hash, _) = bench.record();

    let second = bench.run().await;
    // Uploaded by this run, so not there already.
    assert_eq!(second.summary, uploaded(1, 0));
    assert_eq!(second.done(), [(bench.media("Movie A"), hash.clone())]);
    assert!(!first.progress(Stage::Packing).is_empty());
    assert!(second.progress(Stage::Packing).is_empty());
    second.assert_started_before_progress();
    let (_, bytes) = second.started()[0];
    let archive = LARGE as u64..LARGE as u64 + 1_000;
    assert!(archive.contains(&bytes), "{bytes}");

    let posted = bench.fake.posted();
    let ids: HashSet<&String> = posted.iter().collect();
    let nzb = Nzb::parse(bench.nzb(&hash)).expect("an NZB");
    let segments: usize = nzb.files.iter().map(|file| file.segments.len()).sum();
    let counts = (posted.len(), ids.len(), bench.fake.articles().len());
    assert_eq!(counts, (segments, segments, segments));
    bench.assert_downloads(&second);
    bench.assert_clean();
}

/// A post in progress stays in the folder it was packed into.
#[tokio::test]
async fn continues_in_the_old_staging_folder() {
    let mut bench = Bench::with_movie().await;
    bench.keep_log();
    bench.stopped_at(90, is_sent).await;
    let (hash, _) = bench.record();
    let new = bench.dir.path().join("new");
    let old = std::mem::replace(&mut bench.staging, new);
    assert_eq!(names(&old), [hash.as_str()]);
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    assert_eq!(ran.done(), [(bench.media("Movie A"), hash)]);
    assert!(ran.progress(Stage::Packing).is_empty());
    assert_eq!(bench.left_behind(), 0);
    assert!(names(&old).is_empty());
    bench.assert_downloads(&ran);
    bench.assert_clean();
}

/// Everything is on the server and checked, and then the power goes.
#[tokio::test]
async fn crash_before_done() {
    let bench = Bench::with_movie().await;
    let hash = bench.back_to_checked().await;
    fs::remove_file(bench.state.join("done.jsonl")).expect("the list");
    for kind in ["nzb", "txt"] {
        let file = bench.destination.join(format!("{hash}.{kind}"));
        fs::remove_file(file).expect("a file written after the crash");
    }
    let (posts, stats) = (bench.fake.count("POST"), bench.fake.count("STAT"));

    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    assert_eq!(ran.done()[0].1, hash);
    assert_eq!(bench.fake.count("POST"), posts);
    assert_eq!(bench.fake.count("STAT"), 2 * stats);
    // They were all there.
    assert!(ran.progress(Stage::Recovery).is_empty());
    bench.assert_downloads(&ran);
    bench.assert_clean();
    assert_eq!(bench.run().await.summary, uploaded(0, 1));
}

/// The power goes when the post is marked done and `lost` is done to its
/// staging folder. The next start only cleans up.
async fn cleans_up_after_done(lost: impl Fn(&Path)) {
    let mut bench = Bench::with_movie().await;
    bench.keep_log();
    let hash = bench.back_to_checked().await;
    lost(&bench.staging.join(&hash));
    assert_eq!(bench.in_progress(), [hash]);
    let list = || fs::read(bench.state.join("done.jsonl")).expect("the list");
    let asked = || bench.fake.count("POST") + bench.fake.count("STAT");
    let before = (list(), asked());

    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(0, 1));
    assert!(ran.started().is_empty());
    assert_eq!((list(), asked()), before);
    assert_eq!(bench.left_behind(), 0);
    bench.assert_clean();
}

#[tokio::test]
async fn crash_after_done() {
    cleans_up_after_done(|_| {}).await;
}

#[tokio::test]
async fn crash_after_done_without_staging() {
    cleans_up_after_done(|dir| fs::remove_dir_all(dir).expect("the staging folder")).await;
}

/// Stops a run in the middle of a post, damages its staging folder, and has
/// the next run upload the folder as a new post.
async fn starts_over(damage: impl Fn(&Path, &str)) {
    let mut bench = Bench::with_movie().await;
    bench.keep_log();
    bench.stopped_at(10, is_sent).await;
    let (old, _) = bench.record();
    damage(&bench.staging.join(&old), &old);
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    assert_ne!(ran.done()[0].1, old);
    let line = format!("articles of {old} stay on the server");
    assert!(bench.logged().contains(&line));
    bench.assert_downloads(&ran);
    bench.assert_clean();
}

#[tokio::test]
async fn staging_gone() {
    starts_over(|dir, _| fs::remove_dir_all(dir).expect("the staging folder")).await;
}

/// A post in progress whose recovery files are not the ones this version
/// makes for its volumes, as after an update that cuts them another way. To
/// continue it would write the new files over the ones its articles came
/// from, so the folder is uploaded as a new post.
#[tokio::test]
async fn recovery_files_of_another_version() {
    let mut bench = Bench::with_movie().await;
    bench.keep_log();
    bench.stopped_at(10, is_sent).await;
    let (old, mut record) = bench.record();
    let files = record["files"].as_array_mut().expect("files");
    let last = files.last_mut().expect("a recovery file");
    last["size"] = json!(last["size"].as_u64().expect("its size") + 4);
    let file = bench.state.join(format!("posts/{old}.json"));
    fs::write(file, record.to_string()).expect("the record");

    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    assert_ne!(ran.done()[0].1, old);
    let line = format!("articles of {old} stay on the server");
    assert!(bench.logged().contains(&line));
    bench.assert_downloads(&ran);
    bench.assert_clean();
}

/// The disk with the staging folder is not connected at a start. The run stops
/// and changes nothing, and goes on where it was once the disk is back.
#[tokio::test]
async fn staging_away_at_the_start() {
    for stop_at in [is_packing, is_sent] {
        let bench = Bench::with_movie().await;
        bench.stopped_at(1, stop_at).await;
        let elsewhere = bench.dir.path().join("elsewhere");
        fs::rename(&bench.staging, &elsewhere).expect("a disk that goes");
        let before = bench.on_disk();
        let ran = bench.run().await;
        assert_eq!(ran.summary, stopped(0, &bench.staging_away()));
        assert!(ran.started().is_empty());
        assert!(bench.on_disk() == before);
        fs::rename(&elsewhere, &bench.staging).expect("a disk that comes back");
        assert_eq!(bench.run().await.summary, uploaded(1, 0));
        bench.assert_clean();
    }
}

/// The disk with the staging folder goes at event number `number` of a kind
/// and comes back after the run. Gives what the run said, with the post still
/// in progress.
#[cfg(unix)]
async fn loses_staging(
    bench: &mut Bench,
    number: usize,
    is_it: impl Fn(&Event) -> bool + Send + Sync + 'static,
) -> Summary {
    bench.keep_log();
    let elsewhere = bench.dir.path().join("elsewhere");
    let (from, to) = (bench.staging.clone(), elsewhere.clone());
    let seen = AtomicUsize::new(0);
    let ran = bench
        .watched(move |event, _| {
            if is_it(event) && seen.fetch_add(1, Ordering::Relaxed) + 1 == number {
                fs::rename(&from, &to).expect("a disk that goes");
            }
        })
        .await;
    assert_eq!(bench.in_progress().len(), 1, "one post in progress");
    assert!(!bench.staging.exists());
    fs::rename(&elsewhere, &bench.staging).expect("a disk that comes back");
    assert_eq!(bench.left_behind(), 0);
    ran.summary
}

/// What was uploaded by then is not uploaded again.
#[cfg(unix)]
#[tokio::test]
async fn staging_away_in_the_middle_of_a_post() {
    let mut bench = Bench::with_movie().await;
    let summary = loses_staging(&mut bench, 90, is_sent).await;
    assert_eq!(summary, stopped(0, &bench.staging_away()));
    let (hash, _) = bench.record();
    let before = bench.fake.posted().len();
    assert!((90..150).contains(&before), "{before}");

    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    assert_eq!(ran.done(), [(bench.media("Movie A"), hash)]);
    assert!(ran.progress(Stage::Packing).is_empty());
    let posted = bench.fake.posted();
    let ids: HashSet<&String> = posted.iter().collect();
    assert_eq!(
        (posted.len(), bench.fake.articles().len()),
        (ids.len(), ids.len())
    );
    bench.assert_downloads(&ran);
    bench.assert_clean();
}

#[cfg(unix)]
#[tokio::test]
async fn staging_away_while_packing() {
    let mut bench = Bench::with_movie().await;
    let summary = loses_staging(&mut bench, 1, is_packing).await;
    assert_eq!(summary, stopped(0, &bench.staging_away()));
    assert_eq!(bench.record().1["phase"], "packing");
    assert_eq!(bench.run().await.summary, uploaded(1, 0));
    bench.assert_clean();
}

/// The post is uploaded and counts, and its files are deleted at a later
/// start.
#[cfg(unix)]
#[tokio::test]
async fn staging_away_after_the_check() {
    let mut bench = Bench::with_movie().await;
    let summary = loses_staging(&mut bench, 1, is_checked).await;
    assert_eq!(summary, stopped(1, &bench.staging_away()));
    assert_eq!(bench.run().await.summary, uploaded(0, 1));
    bench.assert_clean();
}

/// A volume that does not have its size.
#[tokio::test]
async fn staging_cut_short() {
    starts_over(|dir, hash| {
        let volume = dir.join(format!("{hash}.7z.002"));
        fs::write(volume, "short").expect("a volume");
    })
    .await;
}

#[tokio::test]
async fn packing_leftover() {
    let mut bench = Bench::with_tree().await;
    bench.keep_log();
    let ran = bench.stopped_at(1, is_packing).await;
    assert_eq!(ran.summary, stopped(0, CONTINUES));
    assert!(bench.fake.posted().is_empty());
    let (old, record) = bench.record();
    assert_eq!(record["phase"], "packing");
    assert_eq!(names(&bench.staging), [old.as_str()]);
    assert!(!names(&bench.staging.join(&old)).is_empty());

    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(4, 0));
    assert!(ran.done().iter().all(|(_, hash)| *hash != old));
    // None of its articles was ever posted.
    assert_eq!(bench.left_behind(), 0);
    bench.assert_clean();
}

/// Folders that cannot be listed, one of them inside a post, and a file that
/// cannot be read.
#[cfg(unix)]
#[tokio::test]
async fn folder_failure() {
    let mut bench = Bench::with_tree().await;
    bench.keep_log();
    let (post, file) = (bench.media("Movie B"), bench.media("Movie B/movie.mkv"));
    bench.write("Movie A/Extras/a.mkv", 10);
    let inside = bench.media("Movie A/Extras");
    let closed = bench.media("Show/Season 1");
    set_mode(&file, 0o000);
    set_mode(&inside, 0o000);
    set_mode(&closed, 0o000);
    let ran = bench.run().await;
    set_mode(&file, 0o644);
    set_mode(&inside, 0o755);
    set_mode(&closed, 0o755);
    let denied = |path: &Path| format!("{}: {DENIED}", path.display());
    let failed = [
        (bench.media("Movie A"), denied(&inside)),
        (post, denied(&file)),
        (closed, DENIED.to_owned()),
    ];
    let failed = failed.map(|(path, reason)| Failure { path, reason });
    let expected = Summary {
        uploaded: 1,
        failed: failed.to_vec(),
        ..Summary::default()
    };
    assert_eq!(ran.summary, expected);
    let lines = bench.logged();
    for Failure { path, reason } in failed {
        assert!(lines.contains(&format!("failed {}: {reason}", path.display())));
        assert!(ran.events.contains(&Event::PostFailed { path, reason }));
    }
    assert_eq!(bench.left_behind(), 0);
    bench.assert_clean();
    assert_eq!(bench.run().await.summary, uploaded(3, 1));
}

#[tokio::test]
async fn no_space() {
    let mut bench = Bench::with_tree().await;
    bench.free = 1_000;
    let ran = bench.run().await;
    assert_eq!((ran.summary.uploaded, ran.summary.failed.len()), (0, 4));
    assert_eq!(ran.summary.stopped, None);
    // 64 MB stay free beside the 0.3 MB of the archive and its recovery
    // files.
    let failure = Failure {
        path: bench.media("Movie A"),
        reason: "needs 64.3 MB free in staging, 1000 B available".to_owned(),
    };
    assert_eq!(ran.summary.failed[0], failure);
    assert!(ran.progress(Stage::Packing).is_empty());
    bench.assert_clean();
}

/// No post could be packed: the run stops at the first, and the reason names
/// the folder.
#[tokio::test]
async fn staging_that_cannot_be_made() {
    let mut bench = Bench::with_tree().await;
    let file = bench.dir.path().join("file");
    fs::write(&file, "").expect("a file");
    bench.staging = file.join("staging");
    let ran = bench.run().await;
    let reason = ran.summary.stopped.clone().unwrap_or_default();
    let named = format!("{}: ", bench.staging.display());
    assert!(reason.starts_with(&named), "{reason:?}");
    assert_eq!(ran.summary, stopped(0, &reason));
    assert!(ran.started().is_empty());
    assert!(bench.in_progress().is_empty());
}

/// A post that gets no folder there fails without a trace.
#[cfg(unix)]
#[tokio::test]
async fn staging_that_cannot_be_written() {
    let bench = Bench::with_movie().await;
    fs::create_dir(&bench.staging).expect("the staging folder");
    set_mode(&bench.staging, 0o555);
    let ran = bench.run().await;
    set_mode(&bench.staging, 0o755);
    assert_eq!((ran.summary.uploaded, ran.summary.failed.len()), (0, 1));
    assert_eq!(ran.summary.stopped, None);
    let reason = &ran.summary.failed[0].reason;
    let named = bench.staging.display().to_string();
    assert!(
        reason.starts_with(&named) && reason.ends_with(DENIED),
        "{reason}"
    );
    bench.assert_clean();
}

#[tokio::test]
async fn server_failure_stops() {
    let mut bench = Bench::with_tree().await;
    bench.keep_log();
    bench.timing.stall = Duration::from_millis(300);
    let fake = bench.fake.clone();
    let ran = bench
        .watched(move |event, _| {
            if is_done(event) {
                fake.set_down(true);
            }
        })
        .await;
    let reason = ran.summary.stopped.clone().expect("a reason");
    assert_eq!(ran.summary, stopped(1, &reason));
    assert!(!reason.is_empty() && reason != CONTINUES, "{reason}");
    assert!(bench.logged().contains(&format!("stopped: {reason}")));
    // The third post was not looked at.
    let started: Vec<PathBuf> = ran.started().into_iter().map(|(path, _)| path).collect();
    assert_eq!(
        started,
        ["Movie A", "Movie B"].map(|path| bench.media(path))
    );
    let (hash, record) = bench.record();
    assert_eq!(record["phase"], "posting");
    assert_eq!(names(&bench.staging), [hash.as_str()]);

    bench.fake.set_down(false);
    bench.timing = timing();
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(3, 1));
    assert_eq!(ran.done()[0], (bench.media("Movie B"), hash));
    bench.assert_downloads(&ran);
    bench.assert_clean();
}

#[tokio::test]
async fn refusals_stop() {
    let bench = Bench::with_tree().await;
    let line = "441 Posting not allowed";
    bench.fake.refuse_articles(ALWAYS, line);
    let ran = bench.run().await;
    assert_eq!(ran.summary, stopped(0, line));
    assert_eq!(ran.started().len(), 1);
    assert_eq!(bench.in_progress().len(), 1);
}

#[tokio::test]
async fn missing_articles_stop() {
    let mut bench = Bench::new().await;
    bench.write("Empty/a", 0);
    bench.write("Next/a", 0);
    bench.config.post.article_size = 100_000;
    bench.fake.lose_articles(ALWAYS);
    let ran = bench.run().await;
    // The archive, the index and one recovery file.
    assert_eq!(ran.summary, stopped(0, "0 of 3 articles found"));
    assert_eq!(ran.started().len(), 1);
    assert_eq!(bench.in_progress().len(), 1);
    assert!(names(&bench.destination).is_empty());
}

/// A server that shows no article says nothing about this one post. Nothing
/// is posted twice, however often the program is started.
#[tokio::test]
async fn articles_that_do_not_show_up() {
    let bench = Bench::with_movie().await;
    bench.fake.answer("STAT", ALWAYS, "430 No such article");
    let ran = bench.run().await;
    let posted = bench.fake.posted();
    let reason = format!("0 of {} articles found", posted.len());
    assert_eq!(ran.summary, stopped(0, &reason));
    let (hash, _) = bench.record();
    let file = bench.state.join(format!("posts/{hash}.journal"));
    let journal = fs::read_to_string(&file).expect("the journal");
    assert_eq!(journal.lines().count(), posted.len());
    assert!(journal.lines().all(|line| line.starts_with("ok ")));

    assert_eq!(bench.run().await.summary, stopped(0, &reason));
    assert_eq!(bench.fake.posted().len(), posted.len());
    let after = fs::read_to_string(&file).expect("the journal");
    assert_eq!(after, journal);

    bench.fake.answer("STAT", 0, "");
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    assert_eq!(ran.done()[0].1, hash);
    assert_eq!(bench.fake.posted(), posted);
    bench.assert_downloads(&ran);
}

#[cfg(unix)]
#[tokio::test]
async fn destination_unwritable() {
    let bench = Bench::with_tree().await;
    set_mode(&bench.destination, 0o555);
    let ran = bench.run().await;
    set_mode(&bench.destination, 0o755);
    let reason = format!("{}: {DENIED}", bench.destination.display());
    assert_eq!(ran.summary, stopped(0, &reason));
    assert_eq!(ran.started().len(), 1);
    assert!(names(&bench.destination).is_empty());
    let done = fs::read(bench.state.join("done.jsonl")).expect("the list");
    assert!(done.is_empty());
    let (hash, _) = bench.record();
    let posted = bench.fake.posted().len();

    let ran = bench.stopped_at(1, is_done).await;
    assert_eq!(ran.summary, stopped(1, CONTINUES));
    assert_eq!(ran.done(), [(bench.media("Movie A"), hash)]);
    assert_eq!(bench.fake.posted().len(), posted);
    bench.assert_downloads(&ran);
}

#[tokio::test]
async fn stop_between_posts() {
    let bench = Bench::with_tree().await;
    let ran = bench.stopped_at(1, is_done).await;
    assert_eq!(ran.summary, stopped(1, CONTINUES));
    assert_eq!(ran.started().len(), 1);
    bench.assert_clean();
}

#[tokio::test]
async fn stop_while_the_recovery_files_are_made() {
    let bench = Bench::with_movie().await;
    let is_recovery = |event: &Event| is_of(event, Stage::Recovery);
    let ran = bench.stopped_at(1, is_recovery).await;
    assert_eq!(ran.summary, stopped(0, CONTINUES));
    let (hash, _) = bench.record();
    let staged = names(&bench.staging.join(&hash));
    assert!(!staged.iter().any(|name| name.ends_with(".par2")));
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    assert_eq!(ran.done()[0].1, hash);
    bench.assert_downloads(&ran);
}

/// Stopped before it does anything: the post in progress stays as it is.
#[tokio::test]
async fn stop_at_the_start() {
    let bench = Bench::with_movie().await;
    bench.stopped_at(10, is_sent).await;
    let (before, posted) = (bench.record(), bench.fake.posted());
    let stop = CancellationToken::new();
    stop.cancel();
    let has_started = Arc::new(AtomicBool::new(false));
    let seen = has_started.clone();
    let report = move |event| {
        let is_start = matches!(event, Event::PostStarted { .. });
        seen.fetch_or(is_start, Ordering::Relaxed);
    };
    let summary = run::run(bench.setup(), Arc::new(report), stop).await;
    assert_eq!(summary, stopped(0, CONTINUES));
    assert!(!has_started.load(Ordering::Relaxed));
    assert_eq!((bench.record(), bench.fake.posted()), (before, posted));
}

/// Stopped while a folder is listed: its post is never begun.
#[tokio::test]
async fn stop_before_a_post_is_saved() {
    let bench = Bench::with_movie().await;
    let stop = CancellationToken::new();
    let mut setup = bench.setup();
    let asked = stop.clone();
    setup.free_space = Arc::new(move |_| {
        asked.cancel();
        Ok(PLENTY)
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = events.clone();
    let report = move |event| seen.lock().expect("the events").push(event);
    let summary = run::run(setup, Arc::new(report), stop).await;
    assert_eq!(summary, stopped(0, CONTINUES));
    let events = std::mem::take(&mut *events.lock().expect("the events"));
    let ran = Ran { summary, events };
    assert!(ran.started().is_empty());
    bench.assert_clean();
}

/// Nobody who quits waits until the server is back.
#[tokio::test]
async fn stop_while_the_server_is_down() {
    let mut bench = Bench::with_movie().await;
    bench.timing.stall = Duration::from_secs(30);
    let fake = bench.fake.clone();
    let (sent, waited) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let stopped_at = Arc::new(OnceLock::new());
    let at = stopped_at.clone();
    let ran = bench
        .watched(move |event, stop| match event {
            Event::Sent { .. } if sent.fetch_add(1, Ordering::Relaxed) == 10 => fake.set_down(true),
            Event::Waiting { .. } if waited.fetch_add(1, Ordering::Relaxed) == 10 => {
                at.set(Instant::now()).expect("one stop");
                stop.cancel();
            }
            _ => {}
        })
        .await;
    assert_eq!(ran.summary, stopped(0, CONTINUES));
    let stopped_at = stopped_at.get().expect("a stop");
    assert!(stopped_at.elapsed() < bench.timing.stall / 3);
    assert_eq!(bench.in_progress().len(), 1);
}

/// Puts a folder where the first recovery file of the one post is written.
fn block_recovery(staging: &Path) {
    let hash = names(staging).remove(0);
    let in_the_way = staging.join(&hash).join(format!("{hash}.par2.tmp"));
    fs::create_dir_all(in_the_way).expect("a folder in the way");
}

/// The recovery files of the first post cannot be written: that ends its
/// upload at once, and the posts after it have a server to go to.
#[tokio::test]
async fn recovery_files_that_cannot_be_written() {
    let mut bench = Bench::with_tree().await;
    bench.keep_log();
    // All articles of the first post would take seconds.
    let late = Duration::from_millis(30);
    bench.fake.slow_at(Point::Stored, ALWAYS, late);
    let (fake, staging) = (bench.fake.clone(), bench.staging.clone());
    let posted_then = Arc::new(AtomicUsize::new(0));
    let posted = posted_then.clone();
    let ran = bench
        .watched(move |event, _| {
            let is_first = posted.load(Ordering::Relaxed) == 0;
            if is_of(event, Stage::Recovery) && is_first {
                // Holds the recovery files back until some articles are up.
                while fake.articles().len() < 4 {
                    std::thread::sleep(Duration::from_millis(1));
                }
                block_recovery(&staging);
            }
            if matches!(event, Event::PostFailed { .. }) {
                posted.store(fake.posted().len(), Ordering::Relaxed);
                fake.slow_at(Point::Stored, 0, late);
            }
        })
        .await;
    assert_eq!((ran.summary.uploaded, ran.summary.failed.len()), (3, 1));
    assert_eq!(ran.summary.stopped, None);
    let Failure { path, reason } = &ran.summary.failed[0];
    assert_eq!(path, &bench.media("Movie A"));
    assert!(reason.starts_with("recovery files: "), "{reason}");
    let posted = posted_then.load(Ordering::Relaxed);
    assert!((4..50).contains(&posted), "{posted}");
    assert_eq!(bench.left_behind(), 1);
    bench.assert_downloads(&ran);
    bench.assert_clean();
}

/// A post in progress whose volumes cannot be read any more fails. This run
/// has tried its folder, the next one takes it as new.
#[cfg(unix)]
#[tokio::test]
async fn staging_that_cannot_be_read() {
    let mut bench = Bench::with_movie().await;
    bench.keep_log();
    let missing = bench.dir.path().join("not there");
    let destination = std::mem::replace(&mut bench.destination, missing.clone());
    let ran = bench.run().await;
    let reason = ran.summary.stopped.expect("a reason");
    let named = format!("{}: ", missing.display());
    assert!(reason.starts_with(&named), "{reason}");
    bench.destination = destination;

    let (hash, _) = bench.record();
    // As if nothing had been posted, so there is something to read for.
    let journal = bench.state.join(format!("posts/{hash}.journal"));
    fs::remove_file(journal).expect("the journal");
    let volume = bench.staging.join(&hash).join(format!("{hash}.7z.001"));
    set_mode(&volume, 0o000);
    let ran = bench.run().await;
    let failure = Failure {
        path: bench.media("Movie A"),
        reason: format!("{}: {DENIED}", volume.display()),
    };
    let expected = Summary {
        failed: vec![failure],
        ..Summary::default()
    };
    assert_eq!(ran.summary, expected);
    assert_eq!(bench.left_behind(), 0);
    bench.assert_clean();
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    assert_ne!(ran.done()[0].1, hash);
}

/// A post in progress can neither be read nor deleted. That is no reason never
/// to upload its folder: the same run packs it as a new post, and it failed
/// only where that does not happen.
#[cfg(unix)]
#[tokio::test]
async fn staging_that_cannot_be_read_or_deleted() {
    let mut bench = Bench::with_movie().await;
    bench.keep_log();
    bench.stopped_at(10, is_sent).await;
    let (old, _) = bench.record();
    let folder = bench.staging.join(&old);
    set_mode(&folder.join(format!("{old}.7z.001")), 0o000);
    set_mode(&folder, 0o555);
    let movie = bench.media("Movie A");
    let empty = bench.dir.path().join("empty");
    fs::create_dir(&empty).expect("another parent folder");
    let parent = std::mem::replace(&mut bench.parent, empty);
    let ran = bench.run().await;
    assert_eq!((ran.summary.uploaded, ran.summary.failed.len()), (0, 1));
    assert_eq!(ran.summary.failed[0].path, movie);
    assert_eq!(bench.in_progress(), [old.as_str()]);

    // The new post fails as well: the folder counts once, for the new reason.
    bench.parent = parent;
    bench.free = 1_000;
    let ran = bench.run().await;
    assert_eq!((ran.summary.uploaded, ran.summary.failed.len()), (0, 1));
    let reason = &ran.summary.failed[0].reason;
    assert!(reason.starts_with("needs "), "{reason}");

    bench.free = PLENTY;
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    // The log has every failure: the old one of each start, and the new one.
    let mut logged = bench.logged();
    logged.retain(|line| line.starts_with(&format!("failed {}: ", movie.display())));
    assert_eq!(logged.len(), 4);
    let (source, new) = ran.done().remove(0);
    assert_eq!(source, movie);
    assert_ne!(new, old);
    bench.assert_downloads(&ran);
    assert_eq!(names(&bench.staging), [old.as_str()]);
    assert_eq!(bench.in_progress(), [old.as_str()]);

    assert_eq!(bench.run().await.summary, uploaded(0, 1));
    set_mode(&folder, 0o755);
    assert_eq!(bench.run().await.summary, uploaded(0, 1));
    bench.assert_clean();
}

/// A post in progress fails, and the walk cannot look into its folder either.
#[cfg(unix)]
#[tokio::test]
async fn failed_folder_counts_once() {
    let bench = Bench::with_movie().await;
    bench.stopped_at(10, is_sent).await;
    let (hash, _) = bench.record();
    let volume = bench.staging.join(&hash).join(format!("{hash}.7z.001"));
    let path = bench.media("Movie A");
    set_mode(&volume, 0o000);
    set_mode(&path, 0o000);
    let ran = bench.run().await;
    set_mode(&path, 0o755);
    let reason = format!("{}: {DENIED}", volume.display());
    let expected = Summary {
        failed: vec![Failure { path, reason }],
        ..Summary::default()
    };
    assert_eq!(ran.summary, expected);
}

#[tokio::test]
async fn state_that_cannot_be_opened() {
    let bench = Bench::with_tree().await;
    fs::write(&bench.state, "").expect("a file in the way");
    let ran = bench.run().await;
    let reason = ran.summary.stopped.clone().expect("a reason");
    let named = format!("{}: ", bench.state.join("posts").display());
    assert!(reason.starts_with(&named), "{reason}");
    assert_eq!(ran.summary, stopped(0, &reason));
    assert_eq!(bench.fake.accepted(), 0);
}

/// A folder that was uploaded is not known from a line that was edited badly.
/// It is not uploaded again before somebody has seen to it.
#[tokio::test]
async fn done_that_cannot_be_read() {
    let bench = Bench::with_tree().await;
    assert_eq!(bench.run().await.summary, uploaded(4, 0));
    let file = bench.state.join("done.jsonl");
    let good = fs::read_to_string(&file).expect("the list");
    let bad = good.replacen("\n{", "\n", 1);
    fs::write(&file, bad).expect("the list");
    let before = bench.on_disk();
    let accepted = bench.fake.accepted();
    let ran = bench.run().await;
    let reason = ran.summary.stopped.clone().unwrap_or_default();
    let named = format!("{}: line 2: ", file.display());
    assert!(reason.starts_with(&named), "{reason:?}");
    assert_eq!(ran.summary, stopped(0, &reason));
    assert!(bench.on_disk() == before);
    assert_eq!(bench.fake.accepted(), accepted);
    fs::write(&file, good).expect("the list");
    assert_eq!(bench.run().await.summary, uploaded(0, 4));
}

/// A record names a folder that is deleted and files that are posted, and
/// anybody could have written it.
#[tokio::test]
async fn record_that_is_not_trusted() {
    let bench = Bench::with_movie().await;
    bench.stopped_at(10, is_sent).await;
    let beside = bench.dir.path().join("beside");
    fs::create_dir(&beside).expect("a folder of somebody else");
    fs::write(beside.join("file"), "kept").expect("a file of somebody else");
    // Two levels above the staging folder of the post.
    let key = bench.dir.path().join("id_ed25519");
    fs::write(key, "a private key").expect("a file of somebody else");
    let (hash, good) = bench.record();
    // Name by name, for the separators of this system: the reason names it.
    let file = bench.state.join("posts").join(format!("{hash}.json"));
    let beside = beside.to_str().expect("a path in Unicode");
    let with_file = |name: &str| {
        let mut files = good["files"].as_array().expect("files").clone();
        files.push(json!({"name": name, "size": 13}));
        Value::from(files)
    };
    let cases = [
        ("hash", json!("")),
        ("hash", json!("../beside")),
        ("hash", json!(hash[1..])),
        ("hash", json!("0".repeat(32))),
        ("folder", json!(beside)),
        ("folder", json!(hash)),
        ("files", json!([])),
        ("files", with_file("../../id_ed25519")),
        ("files", with_file(&format!("{hash}/../../../id_ed25519"))),
        ("files", with_file("..")),
        ("article_size", json!(0)),
        ("volume_size", json!(0)),
    ];
    let posted = bench.fake.posted().len();
    for (key, value) in cases {
        let mut bad = good.clone();
        bad[key] = value.clone();
        fs::write(&file, bad.to_string()).expect("the record");
        let before = bench.on_disk();
        let ran = bench.run().await;
        let reason = ran.summary.stopped.clone().unwrap_or_default();
        let named = format!("{}: ", file.display());
        assert!(reason.starts_with(&named), "{key} {value}: {reason:?}");
        assert_eq!(ran.summary, stopped(0, &reason));
        assert!(bench.on_disk() == before, "{key} {value}");
        assert_eq!(bench.fake.posted().len(), posted);
    }
}

/// Another mcyenc has the state folder, and a post in progress there.
#[tokio::test]
async fn already_running() {
    let bench = Bench::with_movie().await;
    bench.stopped_at(10, is_sent).await;
    let (before, accepted) = (bench.on_disk(), bench.fake.accepted());
    let other = Store::open(&bench.state, &bench.log).expect("the state folder");
    let ran = bench.run().await;
    assert_eq!(ran.summary, stopped(0, "mcyenc is already running"));
    drop(other);
    assert_eq!(ran.events.len(), 1);
    assert!(bench.on_disk() == before);
    assert_eq!(bench.fake.accepted(), accepted);
    assert_eq!(bench.run().await.summary, uploaded(1, 0));
}

/// The state folder takes no more files while the first post is packed.
#[cfg(unix)]
#[tokio::test]
async fn state_that_cannot_be_written() {
    let bench = Bench::with_tree().await;
    let posts = bench.state.join("posts");
    let folder = posts.clone();
    let ran = bench
        .watched(move |event, _| {
            if is_packing(event) {
                set_mode(&folder, 0o555);
            }
        })
        .await;
    set_mode(&posts, 0o755);
    let reason = ran.summary.stopped.clone().expect("a reason");
    assert_eq!(ran.summary, stopped(0, &reason));
    let named = posts.display().to_string();
    assert!(
        reason.starts_with(&named) && reason.ends_with(DENIED),
        "{reason}"
    );
    let (hash, _) = bench.record();
    assert_eq!(names(&bench.staging), [hash]);
    assert_eq!(bench.run().await.summary, uploaded(4, 0));
    bench.assert_clean();
}

/// Puts a file where a folder is: nothing deletes it as a folder.
fn put_file_for(folder: &Path) {
    fs::remove_dir_all(folder).expect("the folder");
    fs::write(folder, "").expect("a file in its place");
}

/// What cannot be deleted is named in the log, and the run goes on. The
/// record stays, so that a later start tries again.
#[tokio::test]
async fn staging_that_cannot_be_deleted() {
    let mut bench = Bench::with_movie().await;
    bench.keep_log();
    bench.stopped_at(1, is_packing).await;
    let (hash, _) = bench.record();
    let folder = bench.staging.join(&hash);
    put_file_for(&folder);
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    let named = format!("{}: ", folder.display());
    let tried = || {
        let lines = bench.logged();
        let named = lines.iter().filter(|line| line.starts_with(&named));
        named.count()
    };
    assert_eq!(tried(), 1);
    assert_eq!(names(&bench.staging), [hash.as_str()]);
    assert_eq!(bench.in_progress(), [hash]);
    assert_eq!(bench.run().await.summary, uploaded(0, 1));
    assert_eq!(tried(), 2);
    fs::remove_file(&folder).expect("the file");
    assert_eq!(bench.run().await.summary, uploaded(0, 1));
    assert_eq!(bench.left_behind(), 0);
    bench.assert_clean();
}

/// The same after a post is done: it is uploaded, and never again.
#[tokio::test]
async fn staging_that_cannot_be_deleted_after_done() {
    let mut bench = Bench::with_movie().await;
    bench.keep_log();
    let staging = bench.staging.clone();
    let ran = bench
        .watched(move |event, _| {
            if is_checked(event) {
                put_file_for(&staging.join(names(&staging).remove(0)));
            }
        })
        .await;
    assert_eq!(ran.summary, uploaded(1, 0));
    let (_, hash) = ran.done().remove(0);
    let folder = bench.staging.join(&hash);
    let named = format!("{}: ", folder.display());
    assert!(bench.logged().iter().any(|line| line.starts_with(&named)));
    assert_eq!(bench.in_progress(), [hash]);
    let posted = bench.fake.posted().len();
    fs::remove_file(&folder).expect("the file");
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(0, 1));
    assert_eq!(bench.fake.posted().len(), posted);
    assert_eq!(bench.left_behind(), 0);
    bench.assert_clean();
}

/// The record of a post that is done cannot be deleted. The run stops, and
/// the post counts: the next start would not upload it.
#[tokio::test]
async fn record_that_cannot_be_deleted() {
    let bench = Bench::with_movie().await;
    let posts = bench.state.join("posts");
    let folder = posts.clone();
    let ran = bench
        .watched(move |event, _| {
            if is_checked(event) {
                put_folder_for_record(&folder);
            }
        })
        .await;
    let reason = ran.summary.stopped.clone().expect("a reason");
    let named = posts.display().to_string();
    assert!(reason.starts_with(&named), "{reason}");
    assert_eq!(ran.summary, stopped(1, &reason));
    assert_eq!(ran.done().len(), 1);
}

/// Puts a folder where the one record is: nothing deletes it as a file.
fn put_folder_for_record(posts: &Path) {
    let names = names(posts);
    let record = names.iter().find(|name| name.ends_with(".json"));
    let record = posts.join(record.expect("a record"));
    fs::remove_file(&record).expect("the record");
    fs::create_dir(record).expect("a folder in its place");
}

/// Why a post failed is not replaced by why it could not be cleaned up.
#[tokio::test]
async fn failed_post_that_cannot_be_deleted() {
    let mut bench = Bench::with_movie().await;
    bench.keep_log();
    let (posts, staging) = (bench.state.join("posts"), bench.staging.clone());
    let is_first = AtomicBool::new(true);
    let ran = bench
        .watched(move |event, _| {
            if is_of(event, Stage::Recovery) && is_first.swap(false, Ordering::Relaxed) {
                block_recovery(&staging);
                put_folder_for_record(&posts);
            }
        })
        .await;
    assert_eq!(ran.summary.stopped, None);
    assert_eq!(ran.summary.failed.len(), 1);
    let Failure { path, reason } = &ran.summary.failed[0];
    assert!(reason.starts_with("recovery files: "), "{reason}");
    let lines = bench.logged();
    assert!(lines.contains(&format!("failed {}: {reason}", path.display())));
    let named = bench.state.join("posts").display().to_string();
    assert!(lines.iter().any(|line| line.starts_with(&named)));
}

/// A bug that panics is about the program, not about the post: the run stops
/// and keeps everything.
#[tokio::test]
async fn panic_keeps_the_post() {
    for is_logged in [false, true] {
        let mut bench = Bench::with_movie().await;
        let mut reason = "internal error".to_owned();
        if is_logged {
            bench.keep_log();
            let log = bench.state.join("mcyenc.log");
            reason = format!("internal error, see {}", log.display());
        }
        let ran = bench
            .watched(|event, _| {
                if is_of(event, Stage::Recovery) {
                    // Without the message a test must not print.
                    std::panic::resume_unwind(Box::new("a bug"));
                }
            })
            .await;
        assert_eq!(ran.summary, stopped(0, &reason));
        let (hash, _) = bench.record();
        let ran = bench.run().await;
        assert_eq!(ran.summary, uploaded(1, 0));
        assert_eq!(ran.done()[0].1, hash);
    }
}

/// One of the program's own folders has the parent folder in it, and so every
/// post.
async fn uploads_from_below(own: fn(&mut Bench) -> &mut PathBuf) {
    let mut bench = Bench::with_tree().await;
    let show = bench.media("Show");
    let above = std::mem::replace(&mut bench.parent, show);
    *own(&mut bench) = above.clone();
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(2, 0));
    bench.assert_downloads(&ran);
    let mut left = names(&above);
    left.retain(|name| above.join(name).is_dir());
    assert_eq!(left, ["Movie A", "Movie B", "Show"]);
}

#[tokio::test]
async fn nzb_folder_above_the_parent() {
    uploads_from_below(|bench| &mut bench.destination).await;
}

#[tokio::test]
async fn staging_above_the_parent() {
    uploads_from_below(|bench| &mut bench.staging).await;
}

/// The program's own folders lie beside the posts.
#[tokio::test]
async fn own_folders_are_no_posts() {
    let mut bench = Bench::with_tree().await;
    bench.write("nzb/before.nzb", 500);
    bench.write("staging/left", 500);
    bench.write("config/config.toml", 500);
    bench.destination = bench.media("nzb");
    bench.staging = bench.media("staging");
    bench.state = bench.media("state");
    bench.config_folder = bench.media("config");
    assert_eq!(bench.run().await.summary, uploaded(4, 0));
    assert_eq!(bench.run().await.summary, uploaded(0, 4));
}

/// The parent folder is refused as a folder of the program: no post could be
/// told from what the program writes there.
#[tokio::test]
async fn own_folder_is_the_parent() {
    let bench = Bench::with_tree().await;
    let parent = bench.parent.clone();
    let refused = async |change: fn(&mut Setup, PathBuf), reason: &str| {
        let before = bench.on_disk();
        let mut setup = bench.setup();
        change(&mut setup, parent.clone());
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let report = move |event| seen.lock().expect("the events").push(event);
        let summary = run::run(setup, Arc::new(report), CancellationToken::new()).await;
        assert_eq!(summary, stopped(0, reason));
        assert_eq!(
            *events.lock().expect("the events"),
            [Event::Finished(summary)]
        );
        assert!(bench.on_disk() == before, "{reason}");
    };
    let nzb = "the NZB folder is the parent folder";
    refused(|setup, parent| setup.destination = parent, nzb).await;
    let staging = "the staging folder is the parent folder";
    refused(|setup, parent| setup.staging = parent, staging).await;
    let state = "the state folder is the parent folder";
    refused(|setup, parent| setup.state = parent, state).await;
    let config = "the config folder is the parent folder";
    refused(|setup, parent| setup.config_folder = parent, config).await;
}

/// A link to the parent folder is given as the parent. The program's own
/// folders lie in it, known by their own paths, and are no posts.
#[cfg(unix)]
#[tokio::test]
async fn own_folders_below_a_link_are_no_posts() {
    let mut bench = Bench::with_tree().await;
    bench.write("nzb/before.nzb", 500);
    bench.write("staging/left", 500);
    bench.write("config/config.toml", 500);
    bench.destination = bench.media("nzb");
    bench.staging = bench.media("staging");
    bench.state = bench.media("state");
    bench.config_folder = bench.media("config");
    bench.parent = bench.dir.path().join("link");
    std::os::unix::fs::symlink(bench.media(""), &bench.parent).expect("a link");
    assert_eq!(bench.run().await.summary, uploaded(4, 0));
    assert_eq!(bench.run().await.summary, uploaded(0, 4));
}

/// The parent folder is a post itself and holds the program's own folders,
/// with a link on the way: in the parent's path, or in theirs. They are not
/// packed: the settings hold the password of the news server.
#[cfg(unix)]
#[tokio::test]
async fn own_folders_behind_a_link_are_never_packed() {
    for link_is_parent in [true, false] {
        let mut bench = Bench::new().await;
        bench.write("notes.txt", 100);
        bench.write("Sub/movie.mkv", 3_000);
        bench.write("nzb/before.nzb", 500);
        bench.write("tmp/staging/left", 500);
        bench.write(".config/mcyenc/config.toml", 500);
        let (real, link) = (bench.media(""), bench.dir.path().join("link"));
        std::os::unix::fs::symlink(&real, &link).expect("a link");
        let (parent, own) = if link_is_parent {
            (link, real)
        } else {
            (real, link)
        };
        bench.parent = parent;
        bench.destination = own.join("nzb");
        bench.staging = own.join("tmp/staging");
        bench.state = own.join("state");
        bench.config_folder = own.join(".config/mcyenc");
        let ran = bench.run().await;
        assert_eq!(ran.summary, uploaded(1, 0), "{link_is_parent}");
        assert_eq!(ran.started()[0].1, 3_100, "{link_is_parent}");
    }
}

/// A link to the parent folder is refused as a folder of the program too.
#[cfg(unix)]
#[tokio::test]
async fn own_folder_is_a_link_to_the_parent() {
    let mut bench = Bench::with_tree().await;
    let link = bench.dir.path().join("link");
    std::os::unix::fs::symlink(&bench.parent, &link).expect("a link");
    bench.staging = link;
    let before = bench.on_disk();
    let reason = "the staging folder is the parent folder";
    assert_eq!(bench.run().await.summary, stopped(0, reason));
    assert!(bench.on_disk() == before);
}

/// All a folder holds is where the settings have the NZB folder.
#[tokio::test]
async fn post_of_own_files_alone() {
    let mut bench = Bench::with_movie().await;
    bench.destination = bench.media("Movie A/movie.mkv");
    let ran = bench.run().await;
    let path = bench.media("Movie A");
    let reason = format!("{}: no files", path.display());
    let expected = Summary {
        failed: vec![Failure { path, reason }],
        ..Summary::default()
    };
    assert_eq!(ran.summary, expected);
    assert!(ran.started().is_empty());
}

/// The parent folder is a post itself, and the program's own folders are in
/// it. The NZBs there hold the passwords of other posts, and the settings the
/// one of the news server.
#[tokio::test]
async fn own_folders_are_never_packed() {
    let mut bench = Bench::new().await;
    bench.write("notes.txt", 100);
    bench.write("Sub/movie.mkv", 3_000);
    bench.write("nzb/before.nzb", 500);
    bench.write("tmp/staging/left", 500);
    bench.write(".config/mcyenc/config.toml", 500);
    bench.destination = bench.media("nzb");
    bench.staging = bench.media("tmp/staging");
    bench.state = bench.media("state");
    bench.config_folder = bench.media(".config/mcyenc");
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    let (source, hash) = ran.done().remove(0);
    assert_eq!(source, bench.parent);
    assert_eq!(ran.started()[0].1, 3_100);
    let list = fs::read_to_string(bench.destination.join(format!("{hash}.txt")));
    let paths = ["Sub/movie.mkv", "notes.txt"].map(|path| bench.media(path));
    let expected = format!("{}\n{}\n", paths[0].display(), paths[1].display());
    assert_eq!(list.expect("the path list"), expected);
}

/// Leaves a post in progress whose files cannot be deleted, in a staging
/// folder below the parent that a later run does not use. Gives its folder.
#[cfg(unix)]
async fn leaves_files_in_an_old_staging_folder(bench: &mut Bench) -> PathBuf {
    let old = bench.media("old staging");
    let staging = std::mem::replace(&mut bench.staging, old);
    bench.stopped_at(1, is_packing).await;
    let folder = bench.staging.join(bench.record().0);
    fs::write(folder.join("left"), "of a post").expect("a file");
    set_mode(&folder, 0o555);
    bench.staging = staging;
    folder
}

/// Such a folder is no post.
#[cfg(unix)]
#[tokio::test]
async fn folder_in_progress_is_no_post() {
    let mut bench = Bench::with_tree().await;
    let folder = leaves_files_in_an_old_staging_folder(&mut bench).await;
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(4, 0));
    assert!(folder.join("left").exists());
    set_mode(&folder, 0o755);
}

/// Nor is it packed with the folder it is in.
#[cfg(unix)]
#[tokio::test]
async fn folder_in_progress_is_never_packed() {
    let mut bench = Bench::new().await;
    bench.write("notes.txt", 100);
    let folder = leaves_files_in_an_old_staging_folder(&mut bench).await;
    let ran = bench.run().await;
    assert_eq!(ran.summary, uploaded(1, 0));
    assert_eq!(ran.started(), [(bench.parent.clone(), 100)]);
    assert!(folder.join("left").exists());
    set_mode(&folder, 0o755);
}

#[tokio::test]
async fn login() {
    let bench = Bench::new().await;
    let login = async |config: &Config| run::login(config, bench.fake.tls(), timing()).await;
    assert_eq!(login(&bench.config).await, Ok(()));
    assert_eq!(bench.fake.logins(), 1);

    let mut wrong = bench.config.clone();
    wrong.server.password = "wrong".to_owned();
    let refused = format!("Login refused: {LOGIN_REFUSED}");
    assert_eq!(login(&wrong).await, Err(refused));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let mut nobody = bench.config.clone();
    nobody.server.port = listener.local_addr().expect("its address").port();
    drop(listener);
    let error = login(&nobody).await.expect_err("nothing listens");
    assert!(error.starts_with("127.0.0.1: "), "{error}");
}

#[tokio::test]
async fn login_through_the_proxy() {
    let bench = Bench::new().await;
    let news = SocketAddr::from(([127, 0, 0, 1], bench.config.server.port));
    let socks = FakeSocks::new(news);
    socks.require("proxy user", "proxy password");
    let addr = socks.start().await;
    let mut config = bench.config.clone();
    config.server.host = NAME.to_owned();
    config.proxy.host = addr.ip().to_string();
    config.proxy.port = addr.port();
    config.proxy.username = "proxy user".to_owned();
    config.proxy.password = "proxy password".to_owned();
    let login = run::login(&config, bench.fake.tls(), timing()).await;
    assert_eq!(login, Ok(()));
    assert_eq!(socks.asked()[0].target, Target::Name(NAME.to_owned()));
}

#[tokio::test]
async fn log_lines() {
    let mut bench = Bench::with_tree().await;
    bench.keep_log();
    // The same failure again and again is one line.
    bench.fake.refuse_logins(10);
    let ran = bench.stopped_at(1, is_done).await;
    assert_eq!(ran.waited(), [LOGIN_REFUSED; 10]);
    let (source, hash) = ran.done().remove(0);
    let source = source.display();
    let mut lines = bench.logged();
    let refused = format!("news server: {LOGIN_REFUSED}");
    let at = lines.iter().position(|line| *line == refused);
    lines.remove(at.expect("the refusal"));
    let expected = [
        format!("started {hash} {source}"),
        format!("done {hash} {source}"),
        format!("stopped: {CONTINUES}"),
        "summary: 1 uploaded, 0 failed, 0 already uploaded".to_owned(),
    ];
    assert_eq!(lines, expected);

    bench.stopped_at(3, is_sent).await;
    let (hash, _) = bench.record();
    bench.run().await;
    let source = bench.media("Movie B");
    let continued = format!("continued {hash} {}", source.display());
    let lines = bench.logged();
    assert!(lines.contains(&continued));
    let last = "summary: 3 uploaded, 0 failed, 1 already uploaded";
    assert_eq!(lines.last().map(String::as_str), Some(last));
}

/// Nor do the events, which end up on the screen.
#[tokio::test]
async fn log_has_no_secrets() {
    let mut bench = Bench::with_tree().await;
    bench.keep_log();
    let password = "s3rver-Passw0rd";
    bench.config.server.password = password.to_owned();
    bench.fake.set_account(USER, password);
    bench.fake.refuse_logins(3);
    let first = bench.stopped_at(10, is_sent).await;
    let (_, record) = bench.record();
    let text = |key: &str| record[key].as_str().expect("a text").to_owned();
    let mut secrets = vec![password.to_owned(), text("password"), text("secret")];
    let second = bench.run().await;
    assert_eq!(second.summary, uploaded(4, 0));
    for hash in bench.written(".nzb") {
        let nzb = Nzb::parse(bench.nzb(&hash)).expect("an NZB");
        secrets.extend(nzb.meta.passwords);
    }
    assert_eq!(secrets.len(), 3 + 4);
    let log = fs::read_to_string(bench.state.join("mcyenc.log")).expect("the log");
    let events = format!("{:?}{:?}", first.events, second.events);
    for secret in secrets {
        assert!(!log.contains(&secret) && !events.contains(&secret));
    }
}
