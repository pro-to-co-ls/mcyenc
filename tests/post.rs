//! Posting and checking one post against the fake news server.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use common::nntp::Refusal;
use common::nntp::{ALWAYS, FakeNntp, FakeServer, Point, Stored};
use futures_util::FutureExt;
use mcyenc::events::{Event, Stage};
use mcyenc::log::Log;
use mcyenc::nntp::{Pool, Server, Timing};
use mcyenc::post::{PostError, Poster};
use mcyenc::state::{Journal, Phase, Record, Store};
use mcyenc::types::{PostFile, SourceFile};
use mcyenc::{ident, pack, par2, plan, post};
use tempfile::TempDir;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const ARTICLE: u64 = 1000;

/// 3, 1 and 3 parts.
const SIZES: [u64; 3] = [2500, 1000, 3000];

/// What a server says that does not have an article.
const NO_ARTICLE: &str = "430 No such article";

/// A wait no passing test sits through.
const LONG: Duration = Duration::from_secs(60);

/// Limits no passing test comes near, and waits of milliseconds.
fn timing() -> Timing {
    Timing {
        connect: Duration::from_secs(5),
        answer: Duration::from_secs(5),
        retry_first: Duration::from_millis(1),
        retry_max: Duration::from_millis(2),
        stall: Duration::from_secs(10),
        check_wait: Duration::from_millis(20),
        recheck: Duration::from_millis(10),
        sync: Duration::from_millis(5),
    }
}

/// A post in its staging folder, a server to post it to, and what the poster
/// reported.
struct Bench {
    dir: TempDir,
    fake: FakeServer,
    server: Server,
    connections: u16,
    pool: Pool,
    record: Record,
    journal: tokio::sync::Mutex<Journal>,
    log: Log,
    events: Mutex<Vec<Event>>,
    stop: CancellationToken,
    /// Cancels `stop` when the server took so many articles.
    stop_after: usize,
}

impl Bench {
    async fn new(sizes: &[u64]) -> Bench {
        Bench::with(sizes, 2, timing()).await
    }

    async fn with(sizes: &[u64], connections: u16, timing: Timing) -> Bench {
        let dir = tempfile::tempdir().expect("a folder");
        let staging = dir.path().join("staging");
        fs::create_dir(&staging).expect("the staging folder");
        let mut files = Vec::new();
        for (index, &size) in sizes.iter().enumerate() {
            let name = format!("h.7z.{:03}", index + 1);
            fs::write(staging.join(&name), content(index, size)).expect("a staging file");
            files.push(PostFile { name, size });
        }
        let record = Record {
            source: "/m/Movie".into(),
            name: "Movie".into(),
            paths: vec!["/m/Movie/a.mkv".into()],
            hash: "h".into(),
            folder: staging.clone(),
            password: "pw".into(),
            poster: "abcdef <ghijkl@mnopqr.net>".into(),
            secret: [7; 32],
            groups: vec!["alt.binaries.misc".into(), "alt.test".into()],
            article_size: ARTICLE,
            volume_size: 3 * ARTICLE,
            recovery_percent: 10,
            phase: Phase::Posting,
            files,
            created: 1,
        };
        let fake = FakeServer::new();
        let addr = FakeNntp::start(fake.clone()).await;
        let server = fake.server(addr, timing);
        let pool = Pool::start(server.clone(), fake.tls(), connections, Arc::new(drop));
        let store = Store::open(&dir.path().join("state"), &Log::discard());
        let store = store.expect("a state folder");
        Bench {
            journal: tokio::sync::Mutex::new(store.journal("h").expect("a journal")),
            log: Log::open(&dir.path().join("state")).expect("a log"),
            dir,
            fake,
            server,
            connections,
            pool,
            record,
            events: Mutex::default(),
            stop: CancellationToken::new(),
            stop_after: usize::MAX,
        }
    }

    /// What the next start of the program begins with.
    async fn restart(&mut self) {
        let server = self.server.clone();
        self.pool = Pool::start(server, self.fake.tls(), self.connections, Arc::new(drop));
        *self.journal.lock().await = self.reopened();
        self.events.lock().expect("the events").clear();
        self.stop = CancellationToken::new();
        self.stop_after = usize::MAX;
    }

    fn staging(&self) -> PathBuf {
        self.dir.path().join("staging")
    }

    fn journal_file(&self) -> PathBuf {
        self.dir.path().join("state/posts/h.journal")
    }

    /// The journal as the next start of the program finds it.
    fn reopened(&self) -> Journal {
        let store = Store::open(&self.dir.path().join("state"), &Log::discard());
        let store = store.expect("the state folder");
        store.journal("h").expect("the journal")
    }

    /// The lines of the journal file, sorted.
    fn lines(&self) -> Vec<String> {
        let text = fs::read_to_string(self.journal_file()).expect("the journal's file");
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        lines.sort();
        lines
    }

    /// The lines of the log without their times.
    fn logged(&self) -> Vec<String> {
        let file = self.dir.path().join("state/mcyenc.log");
        let text = fs::read_to_string(file).expect("the log");
        let after_time = |line: &str| line.split_once(' ').expect("a time").1.to_owned();
        text.lines().map(after_time).collect()
    }

    /// Runs the poster as the program does: on a future that may move from
    /// thread to thread.
    async fn run<T>(&self, work: impl AsyncFnOnce(&Poster<'_>) -> T) -> T {
        let report = |event| {
            let mut events = self.events.lock().expect("the events");
            events.push(event);
            let is_sent = |event: &&Event| matches!(event, Event::Sent { .. });
            if events.iter().filter(is_sent).count() >= self.stop_after {
                self.stop.cancel();
            }
        };
        let poster = Poster {
            pool: &self.pool,
            record: &self.record,
            journal: &self.journal,
            dir: &self.staging(),
            events: &report,
            log: &self.log,
            stop: &self.stop,
        };
        work(&poster).await
    }

    async fn upload_some(&self, files: Range<usize>) -> Result<(), PostError> {
        self.run(async |poster| may_move(poster.upload(files)).await)
            .await
    }

    async fn upload(&self) -> Result<(), PostError> {
        self.upload_some(0..self.record.files.len()).await
    }

    async fn check(&self) -> Result<(), PostError> {
        self.run(async |poster| may_move(poster.check()).await)
            .await
    }

    /// What `Progress` said of a stage, as done and of.
    fn progress(&self, stage: Stage) -> Vec<(u64, u64)> {
        let events = self.events.lock().expect("the events");
        let of_stage = events.iter().filter_map(|event| match event {
            Event::Progress {
                stage: one,
                done,
                of,
            } if *one == stage => Some((*done, *of)),
            _ => None,
        });
        of_stage.collect()
    }

    /// The source bytes of every `Sent`.
    fn sent(&self) -> Vec<u64> {
        let events = self.events.lock().expect("the events");
        let sent = events.iter().filter_map(|event| match event {
            Event::Sent { bytes } => Some(*bytes),
            _ => None,
        });
        sent.collect()
    }

    fn id(&self, file: u32, part: u32, attempt: u32) -> String {
        ident::message_id(&self.record.secret, file, part, attempt)
    }

    /// The article of the first attempt at a part.
    fn article(&self, file: u32, part: u32) -> Stored {
        let article = self.fake.article(&self.id(file, part, 0));
        article.expect("an article of the first attempt")
    }

    /// The IDs of the articles the server has.
    fn kept(&self) -> BTreeSet<String> {
        let articles = self.fake.articles().into_iter();
        articles.map(|article| article.id).collect()
    }

    /// Puts the articles of the server together again and compares them with
    /// the staging files.
    fn assert_downloads(&self) {
        let folder = self.dir.path().join("download");
        fs::create_dir(&folder).expect("a folder for the download");
        for article in self.fake.articles() {
            yenc::DecodeOptions::new(&folder)
                .decode_stream(&article.body[..])
                .expect("a yEnc part");
        }
        for (index, file) in self.record.files.iter().enumerate() {
            let bytes = fs::read(folder.join(&file.name)).expect("a downloaded file");
            assert!(bytes == content(index, file.size), "{}", file.name);
        }
    }

    /// Lets the journal's file grow until no further line fits: the system
    /// has a largest size for a file.
    #[cfg(unix)]
    fn fill_journal(&self) {
        let file = fs::OpenOptions::new().write(true).open(self.journal_file());
        let file = file.expect("the journal's file");
        let (mut fits, mut too_large) = (0, i64::MAX as u64);
        while too_large - fits > 1 {
            let middle = fits + (too_large - fits) / 2;
            match file.set_len(middle) {
                Ok(()) => fits = middle,
                Err(_) => too_large = middle,
            }
        }
        file.set_len(fits).expect("a size that fitted before");
    }
}

/// Only takes what a runtime with several threads can run.
fn may_move<F: Future + Send>(future: F) -> F {
    future
}

/// Bytes without a pattern, others in every file.
fn content(index: usize, size: u64) -> Vec<u8> {
    let mut state = index as u32 + 1;
    let mut next = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    };
    (0..size).map(|_| next()).collect()
}

/// Waits until it is so.
async fn until(is_so: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !is_so() {
        assert!(Instant::now() < end, "it never came to that");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// A stage's progress from `first` articles to all `of` them, one at a time.
fn up_to(first: u64, of: u64) -> Vec<(u64, u64)> {
    (first..=of).map(|done| (done, of)).collect()
}

#[tokio::test]
async fn uploads_all() {
    let bench = Bench::new(&SIZES).await;
    bench.upload().await.expect("an upload");
    let mut subjects: Vec<String> = Vec::new();
    for article in bench.fake.articles() {
        assert_eq!(article.header("From"), Some("abcdef <ghijkl@mnopqr.net>"));
        let groups = article.header("Newsgroups");
        assert_eq!(groups, Some("alt.binaries.misc,alt.test"));
        subjects.push(article.header("Subject").expect("a subject").to_owned());
    }
    subjects.sort();
    let expected = [
        "h [1/3] \"h.7z.001\" yEnc (1/3)",
        "h [1/3] \"h.7z.001\" yEnc (2/3)",
        "h [1/3] \"h.7z.001\" yEnc (3/3)",
        "h [2/3] \"h.7z.002\" yEnc (1/1)",
        "h [3/3] \"h.7z.003\" yEnc (1/3)",
        "h [3/3] \"h.7z.003\" yEnc (2/3)",
        "h [3/3] \"h.7z.003\" yEnc (3/3)",
    ];
    assert_eq!(subjects, expected);
    bench.assert_downloads();
    let journal = bench.reopened();
    for (file, parts) in [(1, 3), (2, 1), (3, 3)] {
        for part in 1..=parts {
            let bytes = bench.article(file, part).body.len() as u64;
            assert_eq!(journal.ok(file, part), Some((0, bytes)));
        }
    }
    assert_eq!(bench.progress(Stage::Uploading), up_to(0, 7));
    let mut sent = bench.sent();
    sent.sort();
    assert_eq!(sent, [500, 1000, 1000, 1000, 1000, 1000, 1000]);
}

#[tokio::test]
async fn sizes_on_boundary() {
    let bench = Bench::new(&[1, ARTICLE, ARTICLE + 1]).await;
    bench.upload().await.expect("an upload");
    assert_eq!(bench.fake.articles().len(), 4);
    let head = |file, part| {
        let body = bench.article(file, part).body;
        let text = String::from_utf8_lossy(&body);
        let lines = text.lines().take_while(|line| line.starts_with("=y"));
        lines.map(str::to_owned).collect::<Vec<_>>()
    };
    assert_eq!(head(1, 1), ["=ybegin line=128 size=1 name=h.7z.001"]);
    assert_eq!(head(2, 1), ["=ybegin line=128 size=1000 name=h.7z.002"]);
    let two = |part| format!("=ybegin part={part} total=2 line=128 size=1001 name=h.7z.003");
    let first = [two(1), "=ypart begin=1 end=1000".to_owned()];
    assert_eq!(head(3, 1), first);
    let second = [two(2), "=ypart begin=1001 end=1001".to_owned()];
    assert_eq!(head(3, 2), second);
    bench.assert_downloads();
}

/// The volumes are uploaded before the recovery files are there. Progress is
/// of the whole post all the same.
#[tokio::test]
async fn uploads_some_files() {
    let bench = Bench::new(&SIZES).await;
    fs::remove_file(bench.staging().join("h.7z.003")).expect("a file that comes later");
    bench.upload_some(0..2).await.expect("the first files");
    assert_eq!(bench.fake.articles().len(), 4);
    let mut progress: Vec<(u64, u64)> = (0..=4).map(|done| (done, 7)).collect();
    assert_eq!(bench.progress(Stage::Uploading), progress);
    fs::write(bench.staging().join("h.7z.003"), content(2, SIZES[2])).expect("the last file");
    bench.upload_some(2..3).await.expect("the last file");
    progress.extend(up_to(4, 7));
    assert_eq!(bench.progress(Stage::Uploading), progress);
    bench.assert_downloads();
}

#[tokio::test]
async fn continues() {
    let bench = Bench::new(&SIZES).await;
    {
        let mut journal = bench.journal.lock().await;
        for (file, part, attempt) in [(1, 2, 0), (2, 1, 3), (3, 3, 0)] {
            journal.record_ok(file, part, attempt, 9).expect("an ok");
        }
        journal.record_no(3, 1, 0).expect("a no");
    }
    bench.upload().await.expect("an upload");
    let ids = [(1, 1, 0), (1, 3, 0), (3, 1, 1), (3, 2, 0)];
    let ids = ids.map(|(file, part, attempt)| bench.id(file, part, attempt));
    assert_eq!(bench.kept(), BTreeSet::from(ids));
    assert_eq!(bench.fake.count("POST"), 4);
    assert_eq!(bench.progress(Stage::Uploading), up_to(3, 7));
    // Nothing is left.
    bench.upload().await.expect("an upload of nothing");
    assert_eq!(bench.fake.count("POST"), 4);
}

/// As many articles at a time as there are connections.
#[tokio::test]
async fn in_flight() {
    let bench = Bench::with(&SIZES, 3, timing()).await;
    bench.fake.hang_at(Point::Stored, ALWAYS);
    tokio::select! {
        _ = bench.upload() => panic!("nothing was answered"),
        () = until(|| bench.fake.articles().len() == 3) => {}
    }
}

/// The server took a part, and the program died before it wrote that down.
#[tokio::test]
async fn found_by_stat() {
    let bench = Bench::new(&SIZES).await;
    bench.upload().await.expect("an upload");
    let lines = bench.lines();
    let rest: Vec<&String> = lines
        .iter()
        .filter(|line| !line.starts_with("ok 2 1 "))
        .collect();
    assert_eq!(rest.len(), 6);
    let text: String = rest.iter().map(|line| format!("{line}\n")).collect();
    fs::write(bench.journal_file(), text).expect("the journal without one line");
    *bench.journal.lock().await = bench.reopened();
    bench.events.lock().expect("the events").clear();

    bench.upload().await.expect("an upload");
    let posted = bench.fake.posted();
    assert_eq!((posted.len(), &posted[7]), (8, &bench.id(2, 1, 0)));
    assert_eq!(bench.fake.count("STAT"), 1);
    assert_eq!(bench.fake.articles().len(), 7);
    assert_eq!(bench.lines(), lines);
    assert_eq!(bench.progress(Stage::Uploading), up_to(6, 7));
    // The server took it before, not now.
    assert!(bench.sent().is_empty());
}

#[tokio::test]
async fn lost_answer() {
    let bench = Bench::new(&SIZES).await;
    bench.fake.drop_at(Point::Stored, 1);
    bench.upload().await.expect("an upload");
    assert_eq!(bench.fake.count("STAT"), 1);
    assert_eq!(bench.fake.posted().len(), 7);
    assert_eq!(bench.fake.articles().len(), 7);
    let lines = bench.lines();
    assert_eq!(lines.len(), 7);
    assert!(
        lines.iter().all(|line| line.starts_with("ok ")),
        "{lines:?}"
    );
    assert_eq!(bench.progress(Stage::Uploading), up_to(0, 7));
}

/// The answer takes too long, and the article comes in a moment after that.
/// Asked at once, the server would not have it yet, and get it a second time.
#[tokio::test]
async fn late_article() {
    let late = Timing {
        answer: Duration::from_millis(100),
        retry_first: Duration::from_millis(300),
        retry_max: Duration::from_millis(300),
        ..timing()
    };
    let bench = Bench::with(&[10], 2, late).await;
    let wait = Duration::from_millis(200);
    bench.fake.slow_at(Point::Article, 1, wait);
    bench.upload().await.expect("an upload");
    assert_eq!(bench.kept(), BTreeSet::from([bench.id(1, 1, 0)]));
    let lines = bench.lines();
    assert!(lines[0].starts_with("ok 1 1 0 "), "{lines:?}");
    assert_eq!((bench.fake.count("POST"), bench.fake.count("STAT")), (1, 1));
}

/// The article never came in. The wait before the question was the wait
/// before the next attempt.
#[tokio::test]
async fn one_wait_after_a_lost_article() {
    let slow = Timing {
        retry_first: Duration::from_millis(300),
        retry_max: LONG,
        ..timing()
    };
    let bench = Bench::with(&[10], 2, slow).await;
    bench.fake.drop_at(Point::Article, 1);
    let started = Instant::now();
    bench.upload().await.expect("an upload");
    let took = started.elapsed();
    assert!(took >= slow.retry_first, "{took:?}");
    // A second wait would be of 600 ms.
    assert!(took < Duration::from_millis(800), "{took:?}");
    let lines = bench.lines();
    assert_eq!((lines.len(), lines[0].as_str()), (2, "no 1 1 0"));
}

#[tokio::test]
async fn new_id_after_refusal() {
    let bench = Bench::new(&[10]).await;
    bench.fake.refuse_articles(2, "441 No");
    bench.upload().await.expect("an upload");
    let ids = [0, 1, 2].map(|attempt| bench.id(1, 1, attempt));
    assert_eq!(BTreeSet::from(ids.clone()).len(), 3);
    assert_eq!(bench.fake.posted(), ids);
    let bytes = bench.fake.articles()[0].body.len();
    let ok = format!("ok 1 1 2 {bytes}");
    assert_eq!(bench.lines(), ["no 1 1 0", "no 1 1 1", ok.as_str()]);
    assert_eq!(bench.fake.count("STAT"), 2);
}

/// The waits between the attempts are the pool's, and they grow.
#[tokio::test]
async fn waits_between_attempts() {
    let slow = Timing {
        retry_first: Duration::from_millis(20),
        retry_max: Duration::from_millis(40),
        ..timing()
    };
    let bench = Bench::with(&[10], 1, slow).await;
    bench.fake.refuse_articles(3, "441 No");
    let started = Instant::now();
    bench.upload().await.expect("an upload");
    assert!(started.elapsed() >= Duration::from_millis(20 + 40 + 40));
}

#[tokio::test]
async fn refused_ten_times() {
    let bench = Bench::new(&[10]).await;
    bench.fake.refuse_articles(ALWAYS, "441 No");
    let error = bench.upload().await.expect_err("a refusal");
    assert!(matches!(&error, PostError::Refused(line) if line == "441 No"));
    assert_eq!(error.to_string(), "441 No");
    let lines: Vec<String> = (0..10).map(|attempt| format!("no 1 1 {attempt}")).collect();
    assert_eq!(bench.lines(), lines);
    assert_eq!(bench.fake.posted().len(), 10);
    // The next start has 10 tries again.
    bench.fake.refuse_articles(9, "441 No");
    bench.upload().await.expect("an upload");
    assert_eq!(bench.reopened().attempt(1, 1), 20);
}

/// The server never said anything about the article.
#[tokio::test]
async fn lost_ten_times() {
    let bench = Bench::new(&[10]).await;
    bench.fake.drop_at(Point::Article, ALWAYS);
    let error = bench.upload().await.expect_err("no answer");
    assert!(matches!(&error, PostError::Refused(_)), "{error:?}");
    assert_eq!(error.to_string(), "connection lost");
    assert_eq!(bench.lines().len(), 10);
}

#[tokio::test]
async fn stalled() {
    let short = Timing {
        stall: Duration::from_millis(300),
        ..timing()
    };
    let mut bench = Bench::with(&SIZES, 2, short).await;
    bench.fake.set_down(true);
    let started = Instant::now();
    let error = bench.upload().await.expect_err("a stall");
    assert!(matches!(&error, PostError::Stalled(_)), "{error:?}");
    assert!(!error.to_string().is_empty());
    assert!(started.elapsed() >= short.stall);
    assert!(bench.lines().is_empty());
    // The screen has a bar to show although nothing was taken.
    assert_eq!(bench.progress(Stage::Uploading), [(0, 7)]);

    // The same when it goes down before the check.
    bench.fake.set_down(false);
    bench.restart().await;
    bench.upload().await.expect("an upload");
    let lines = bench.lines();
    bench.fake.set_down(true);
    let error = bench.check().await.expect_err("still a stall");
    assert!(matches!(&error, PostError::Stalled(_)), "{error:?}");
    assert_eq!(bench.lines(), lines);
}

/// The stop comes while the server has an article and did not say so yet.
#[tokio::test]
async fn stops() {
    let mut bench = Bench::new(&SIZES).await;
    bench.stop_after = 1;
    let late = Duration::from_millis(100);
    bench.fake.slow_at(Point::Stored, 1, late);
    let started = Instant::now();
    let error = bench.upload().await.expect_err("a stop");
    assert!(started.elapsed() >= late);
    assert!(matches!(error, PostError::Stopped), "{error:?}");
    assert_eq!(error.to_string(), "stopped");
    let journal = bench.reopened();
    let mut taken = BTreeSet::new();
    for (file, parts) in [(1, 3), (2, 1), (3, 3)] {
        for part in 1..=parts {
            if let Some((attempt, _)) = journal.ok(file, part) {
                taken.insert(bench.id(file, part, attempt));
            }
        }
    }
    assert_eq!(taken.len(), 2);
    assert_eq!(taken, bench.kept());
}

/// The server is down, so no part is being sent. Nobody who quits waits until
/// it is back.
#[tokio::test]
async fn stops_in_an_outage() {
    let bench = Bench::new(&SIZES).await;
    bench.fake.refuse_logins(ALWAYS);
    let started = Instant::now();
    let stop = async {
        until(|| bench.fake.count("AUTHINFO") > 0).await;
        bench.stop.cancel();
    };
    let (uploaded, ()) = tokio::join!(bench.upload(), stop);
    assert!(matches!(uploaded, Err(PostError::Stopped)), "{uploaded:?}");
    assert!(started.elapsed() < timing().stall / 5);
    assert!(bench.lines().is_empty());
}

/// The server has the article, and the connection breaks after the stop:
/// nobody can say any more what became of it, so the journal does not either.
/// The next start finds it.
#[tokio::test]
async fn stops_with_an_answer_lost() {
    let mut bench = Bench::new(&[10]).await;
    bench.fake.hang_at(Point::Stored, 1);
    let stop = async {
        until(|| bench.fake.articles().len() == 1).await;
        bench.stop.cancel();
        bench.fake.kick("");
    };
    let (uploaded, ()) = tokio::join!(bench.upload(), stop);
    assert!(matches!(uploaded, Err(PostError::Stopped)), "{uploaded:?}");
    assert!(bench.lines().is_empty());
    assert_eq!(bench.fake.count("STAT"), 0);

    bench.restart().await;
    bench.upload().await.expect("an upload");
    assert_eq!(bench.fake.posted(), [bench.id(1, 1, 0), bench.id(1, 1, 0)]);
    assert_eq!(bench.fake.articles().len(), 1);
    let attempt = bench.reopened().ok(1, 1).map(|(attempt, _)| attempt);
    assert_eq!(attempt, Some(0));
}

/// The same with an article that is refused after the stop.
#[tokio::test]
async fn stops_with_a_refusal_on_its_way() {
    let bench = Bench::new(&[10]).await;
    bench.fake.refuse_articles(1, "441 No");
    let late = Duration::from_millis(50);
    bench.fake.slow_at(Point::Article, 1, late);
    let stop = async {
        until(|| bench.fake.count("POST") == 1).await;
        bench.stop.cancel();
    };
    let (uploaded, ()) = tokio::join!(bench.upload(), stop);
    assert!(matches!(uploaded, Err(PostError::Stopped)), "{uploaded:?}");
    assert_eq!(bench.fake.posted().len(), 1);
    assert!(bench.lines().is_empty());
    assert_eq!(bench.fake.count("STAT"), 0);
}

/// One part is cut off by the stop, the other one is taken after it and
/// cannot be written down.
#[cfg(unix)]
#[tokio::test]
async fn a_stop_hides_no_failure() {
    let bench = Bench::new(&[10, 10]).await;
    bench.fake.allow(Some((1, Refusal::Login)));
    let late = Duration::from_millis(50);
    bench.fake.slow_at(Point::Stored, 1, late);
    bench.fill_journal();
    let stop = async {
        until(|| bench.fake.articles().len() == 1).await;
        bench.stop.cancel();
    };
    let (uploaded, ()) = tokio::join!(bench.upload(), stop);
    assert!(matches!(uploaded, Err(PostError::State(_))), "{uploaded:?}");
    assert_eq!(bench.fake.count("POST"), 1);
}

/// One connection: the part being sent gets its answer, no other is started.
#[tokio::test]
async fn stops_before_the_next_part() {
    let mut bench = Bench::with(&SIZES, 1, timing()).await;
    bench.stop_after = 1;
    let error = bench.upload().await.expect_err("a stop");
    assert!(matches!(error, PostError::Stopped), "{error:?}");
    assert_eq!(bench.fake.count("POST"), 1);
    assert_eq!(bench.lines().len(), 1);
    let error = bench.upload().await.expect_err("still a stop");
    assert!(matches!(error, PostError::Stopped), "{error:?}");
    assert_eq!(bench.fake.count("POST"), 1);
}

/// Nobody who quits waits for the next attempt.
#[tokio::test]
async fn stops_a_wait() {
    let slow = Timing {
        retry_first: LONG,
        retry_max: LONG,
        ..timing()
    };
    let bench = Bench::with(&[10], 1, slow).await;
    bench.fake.refuse_articles(ALWAYS, "441 No");
    let started = Instant::now();
    let stop = async {
        until(|| !bench.lines().is_empty()).await;
        bench.stop.cancel();
    };
    let (uploaded, ()) = tokio::join!(bench.upload(), stop);
    let error = uploaded.expect_err("a stop");
    assert!(matches!(error, PostError::Stopped), "{error:?}");
    assert!(started.elapsed() < LONG / 2);
    assert_eq!(bench.lines(), ["no 1 1 0"]);
}

/// The first part waits for its next attempt when the second file turns out
/// not to be there. That ends the upload, not the wait.
#[tokio::test]
async fn unreadable_file() {
    let slow = Timing {
        retry_first: LONG,
        retry_max: LONG,
        ..timing()
    };
    let bench = Bench::with(&[10, 10, 10], 2, slow).await;
    bench.fake.refuse_articles(ALWAYS, "441 No");
    let gone = bench.staging().join("h.7z.002");
    fs::remove_file(&gone).expect("a staging file");
    let started = Instant::now();
    let error = bench.upload().await.expect_err("a missing file");
    assert!(started.elapsed() < LONG / 2);
    assert!(matches!(&error, PostError::Io(_)), "{error:?}");
    let text = error.to_string();
    assert!(text.starts_with(&format!("{}: ", gone.display())), "{text}");
    // The part being sent got its answer, the third file was not started.
    assert_eq!(bench.lines(), ["no 1 1 0"]);
    assert_eq!(bench.fake.posted(), [bench.id(1, 1, 0)]);
}

/// The second file is not there, and then the server never answers for the
/// first one.
#[tokio::test]
async fn reports_the_first_failure() {
    let short = Timing {
        stall: Duration::from_millis(100),
        ..timing()
    };
    let bench = Bench::with(&[10, 10], 2, short).await;
    bench.fake.hang_at(Point::Stored, ALWAYS);
    fs::remove_file(bench.staging().join("h.7z.002")).expect("a staging file");
    let started = Instant::now();
    let error = bench.upload().await.expect_err("a missing file");
    assert!(started.elapsed() >= short.stall);
    assert!(matches!(&error, PostError::Io(_)), "{error:?}");
}

/// A staging file that is shorter than the record says.
#[tokio::test]
async fn cut_file() {
    let bench = Bench::new(&[1500]).await;
    fs::write(bench.staging().join("h.7z.001"), content(0, 1400)).expect("a shorter file");
    let error = bench.upload().await.expect_err("bytes that are not there");
    assert!(matches!(&error, PostError::Io(_)), "{error:?}");
    assert!(!bench.kept().contains(&bench.id(1, 2, 0)));
}

#[cfg(unix)]
#[tokio::test]
async fn journal_that_takes_no_line() {
    let bench = Bench::with(&SIZES, 1, timing()).await;
    bench.fill_journal();
    let error = bench.upload().await.expect_err("a journal that is full");
    assert!(matches!(&error, PostError::State(_)), "{error:?}");
    let text = error.to_string();
    let file = bench.journal_file();
    assert!(text.starts_with(&format!("{}: ", file.display())), "{text}");
    assert_eq!(bench.fake.count("POST"), 1);

    // An ID that is used up has to be written down as well.
    let bench = Bench::with(&SIZES, 1, timing()).await;
    bench.fake.refuse_articles(ALWAYS, "441 No");
    bench.fill_journal();
    let error = bench.upload().await.expect_err("a journal that is full");
    assert!(matches!(&error, PostError::State(_)), "{error:?}");
    assert_eq!(bench.fake.count("POST"), 1);
}

/// `/dev/null` takes every line and refuses to be synced.
#[cfg(unix)]
async fn never_synced(sizes: &[u64], connections: u16, timing: Timing) -> Bench {
    let bench = Bench::with(sizes, connections, timing).await;
    let file = bench.journal_file();
    fs::remove_file(&file).expect("the journal's file");
    std::os::unix::fs::symlink("/dev/null", &file).expect("a link");
    *bench.journal.lock().await = bench.reopened();
    bench
}

/// The sync that fails here comes long before the upload would end.
#[cfg(unix)]
#[tokio::test]
async fn syncs_while_uploading() {
    let slow = Timing {
        retry_first: LONG,
        retry_max: LONG,
        ..timing()
    };
    let bench = never_synced(&[10], 1, slow).await;
    bench.fake.refuse_articles(ALWAYS, "441 No");
    let started = Instant::now();
    let error = bench.upload().await.expect_err("no sync");
    assert!(matches!(&error, PostError::State(_)), "{error:?}");
    assert!(started.elapsed() < LONG / 2);
}

/// One part was refused ten times when the sync fails, and the other one is
/// still being sent.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_sync_hides_no_failure() {
    let rare = Timing {
        sync: Duration::from_millis(400),
        ..timing()
    };
    let bench = never_synced(&[10, 10], 2, rare).await;
    bench.fake.refuse_articles(ALWAYS, "441 No");
    let late = Duration::from_millis(600);
    bench.fake.slow_at(Point::Article, 1, late);
    let started = Instant::now();
    let error = bench.upload().await.expect_err("a refusal");
    assert!(started.elapsed() >= late);
    assert!(matches!(&error, PostError::Refused(_)), "{error:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn syncs_before_it_returns() {
    let rare = Timing {
        sync: LONG,
        ..timing()
    };
    let bench = never_synced(&SIZES, 1, rare).await;
    let error = bench.upload().await.expect_err("no sync");
    assert!(matches!(&error, PostError::State(_)), "{error:?}");
    assert_eq!(bench.fake.articles().len(), 7);
    let error = bench.check().await.expect_err("no sync");
    assert!(matches!(&error, PostError::State(_)), "{error:?}");
    // What went wrong first is what is reported.
    bench.stop.cancel();
    let error = bench.check().await.expect_err("a stop");
    assert!(matches!(&error, PostError::Stopped), "{error:?}");
}

/// Another task uses the journal all the time. The lock goes to whoever asked
/// first, so nothing may wait for it that keeps another one in line from
/// taking its turn.
#[tokio::test]
async fn shares_the_journal() {
    let busy = Timing {
        sync: Duration::from_millis(1),
        ..timing()
    };
    let bench = Bench::with(&[60 * ARTICLE], 4, busy).await;
    let use_it = async {
        loop {
            let _journal = bench.journal.lock().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let both = async {
        tokio::select! {
            uploaded = bench.upload() => uploaded.expect("an upload"),
            () = use_it => {}
        }
        bench.check().await.expect("a check");
    };
    let limit = Duration::from_secs(5);
    let done = tokio::time::timeout(limit, both).await;
    done.expect("nobody waits for ever");
    assert_eq!(bench.fake.articles().len(), 60);
}

#[tokio::test]
async fn check_passes() {
    let bench = Bench::new(&SIZES).await;
    bench.upload().await.expect("an upload");
    let lines = bench.lines();
    let started = Instant::now();
    bench.check().await.expect("a check");
    assert!(started.elapsed() >= timing().check_wait);
    assert_eq!((bench.fake.count("POST"), bench.fake.count("STAT")), (7, 7));
    assert_eq!(bench.progress(Stage::Checking), up_to(0, 7));
    assert_eq!(bench.lines(), lines);
}

/// Articles that show up late are not posted again.
#[tokio::test]
async fn check_asks_again() {
    for rounds in [1, 2] {
        let bench = Bench::new(&SIZES).await;
        bench.upload().await.expect("an upload");
        let lines = bench.lines();
        bench.fake.answer("STAT", rounds * 7, NO_ARTICLE);
        let started = Instant::now();
        bench.check().await.expect("a check");
        let waited = timing().check_wait + rounds as u32 * timing().recheck;
        assert!(started.elapsed() >= waited);
        let commands = (bench.fake.count("POST"), bench.fake.count("STAT"));
        assert_eq!(commands, (7, (rounds + 1) * 7));
        assert_eq!(bench.progress(Stage::Checking), up_to(0, 7));
        assert_eq!(bench.lines(), lines);
        assert!(bench.logged().is_empty());
    }
}

/// Only what was not there is asked for again.
#[tokio::test]
async fn check_asks_again_for_some() {
    let bench = Bench::new(&SIZES).await;
    bench.upload().await.expect("an upload");
    bench.fake.answer("STAT", 3, NO_ARTICLE);
    bench.check().await.expect("a check");
    assert_eq!(
        (bench.fake.count("POST"), bench.fake.count("STAT")),
        (7, 10)
    );
    assert_eq!(bench.progress(Stage::Checking), up_to(0, 7));
    assert!(bench.logged().is_empty());
}

#[tokio::test]
async fn check_reposts() {
    let bench = Bench::new(&SIZES).await;
    bench.fake.lose_articles(1);
    bench.upload().await.expect("an upload");
    assert_eq!(bench.fake.articles().len(), 6);
    let started = Instant::now();
    bench.check().await.expect("a check");
    assert!(started.elapsed() >= 2 * (timing().check_wait + timing().recheck));
    // Only the part that was missing is asked for again, and only when it
    // still is it is posted again.
    assert_eq!(
        (bench.fake.count("POST"), bench.fake.count("STAT")),
        (8, 10)
    );
    assert_eq!(bench.logged(), ["repost h: 1 of 7 articles not found"]);
    assert_eq!(bench.progress(Stage::Checking), up_to(0, 7));
    let journal = bench.reopened();
    let files = post::nzb_files(&bench.record, &journal).expect("every part");
    let segments = files.iter().flat_map(|file| &file.segments);
    let ids: BTreeSet<String> = segments.map(|one| one.message_id.clone()).collect();
    assert_eq!(ids, bench.kept());
    let lost = bench.fake.posted()[0].clone();
    assert!(!ids.contains(&lost));
    let lines = bench.lines();
    let second = lines.iter().filter(|line| line.starts_with("no "));
    assert_eq!(second.count(), 1);
}

/// That says something about the server and nothing about the post: it is
/// not posted again, by this check or a later one.
#[tokio::test]
async fn check_finds_nothing() {
    let mut bench = Bench::new(&SIZES).await;
    bench.upload().await.expect("an upload");
    let lines = bench.lines();
    assert!(lines.len() == 7 && lines.iter().all(|line| line.starts_with("ok ")));
    bench.fake.answer("STAT", ALWAYS, NO_ARTICLE);
    for start in 1..=2 {
        bench.upload().await.expect("nothing to upload");
        let error = bench.check().await.expect_err("nothing there");
        assert!(
            matches!(error, PostError::Missing { found: 0, of: 7 }),
            "{error:?}"
        );
        assert_eq!(error.to_string(), "0 of 7 articles found");
        let commands = (bench.fake.count("POST"), bench.fake.count("STAT"));
        assert_eq!(commands, (7, start * 3 * 7));
        assert_eq!(bench.progress(Stage::Checking), [(0, 7)]);
        assert_eq!(bench.lines(), lines);
        bench.restart().await;
    }
    assert!(bench.logged().is_empty());
    bench.fake.answer("STAT", 0, NO_ARTICLE);
    bench.check().await.expect("a check");
    assert_eq!(bench.fake.posted().len(), 7);
}

#[test]
fn missing_articles() {
    let missing = |found, of| PostError::Missing { found, of }.to_string();
    assert_eq!(missing(0, 13_702), "0 of 13,702 articles found");
    assert_eq!(missing(13_701, 13_702), "13,701 of 13,702 articles found");
}

#[tokio::test]
async fn check_fails_for_one_part() {
    let bench = Bench::new(&SIZES).await;
    bench.upload().await.expect("an upload");
    assert!(bench.fake.remove(&bench.id(3, 2, 0)));
    bench.fake.lose_articles(ALWAYS);
    let error = bench.check().await.expect_err("one is not there");
    assert!(
        matches!(error, PostError::Missing { found: 6, of: 7 }),
        "{error:?}"
    );
    let reposted = [1, 2].map(|attempt| bench.id(3, 2, attempt));
    assert_eq!(bench.fake.posted()[7..], reposted);
    assert_eq!(bench.fake.count("STAT"), 7 + 2 + 3 + 3);
    let line = "repost h: 1 of 7 articles not found";
    assert_eq!(bench.logged(), [line, line]);
    // The next start posts it once more.
    let lines = bench.lines();
    let refused = lines.iter().filter(|line| line.starts_with("no "));
    assert!(refused.eq(&["no 3 2 0", "no 3 2 1", "no 3 2 2"]));
    assert!(post::nzb_files(&bench.record, &bench.reopened()).is_err());
}

/// A part that was never posted is missing like one the server lost.
#[tokio::test]
async fn check_posts_what_was_never_posted() {
    let bench = Bench::new(&SIZES).await;
    bench.upload_some(0..2).await.expect("the first files");
    bench.check().await.expect("a check");
    assert_eq!(bench.fake.articles().len(), 7);
    assert_eq!((bench.fake.count("POST"), bench.fake.count("STAT")), (7, 7));
    assert!(post::nzb_files(&bench.record, &bench.reopened()).is_ok());
}

#[tokio::test]
async fn check_stops() {
    let slow = Timing {
        check_wait: LONG,
        ..timing()
    };
    let bench = Bench::with(&SIZES, 2, slow).await;
    bench.upload().await.expect("an upload");
    let started = Instant::now();
    let stop = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        bench.stop.cancel();
    };
    let (checked, ()) = tokio::join!(bench.check(), stop);
    assert!(matches!(checked, Err(PostError::Stopped)), "{checked:?}");
    assert!(started.elapsed() < LONG / 2);
    assert_eq!(bench.fake.count("STAT"), 0);
    // It is there during the wait already.
    assert_eq!(bench.progress(Stage::Checking), [(0, 7)]);
}

/// Nor does the wait before it asks again hold anybody up.
#[tokio::test]
async fn check_stops_before_it_asks_again() {
    let slow = Timing {
        recheck: LONG,
        ..timing()
    };
    let bench = Bench::with(&SIZES, 2, slow).await;
    bench.upload().await.expect("an upload");
    let lines = bench.lines();
    // One is there: the others would be posted again.
    bench.fake.answer("STAT", 6, NO_ARTICLE);
    let started = Instant::now();
    let stop = async {
        until(|| bench.fake.count("STAT") == 7).await;
        // For the last answers.
        tokio::time::sleep(Duration::from_millis(20)).await;
        bench.stop.cancel();
    };
    let (checked, ()) = tokio::join!(bench.check(), stop);
    assert!(matches!(checked, Err(PostError::Stopped)), "{checked:?}");
    assert!(started.elapsed() < LONG / 2);
    assert_eq!((bench.fake.count("POST"), bench.fake.count("STAT")), (7, 7));
    assert_eq!(bench.lines(), lines);
    assert!(bench.logged().is_empty());
    // The pool is halted.
    let stat = bench.pool.stat(bench.id(1, 1, 0)).now_or_never();
    assert!(matches!(stat, Some(Err(_))), "{stat:?}");
}

/// The server does not answer, and nobody who quits waits until it does.
#[tokio::test]
async fn check_stops_while_asking() {
    let bench = Bench::new(&SIZES).await;
    bench.upload().await.expect("an upload");
    bench.fake.hang_at(Point::Stat, ALWAYS);
    let started = Instant::now();
    let stop = async {
        until(|| bench.fake.count("STAT") == 2).await;
        bench.stop.cancel();
    };
    let (checked, ()) = tokio::join!(bench.check(), stop);
    assert!(matches!(checked, Err(PostError::Stopped)), "{checked:?}");
    assert!(started.elapsed() < timing().answer);
    assert!(bench.lines().iter().all(|line| line.starts_with("ok ")));
    // The pool is halted: it answers nothing any more.
    let stat = bench.pool.stat(bench.id(1, 1, 0)).now_or_never();
    assert!(matches!(stat, Some(Err(_))), "{stat:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn check_with_a_journal_that_takes_no_line() {
    let bench = Bench::new(&SIZES).await;
    bench.fake.lose_articles(1);
    bench.upload().await.expect("an upload");
    bench.fill_journal();
    let error = bench.check().await.expect_err("a journal that is full");
    assert!(matches!(&error, PostError::State(_)), "{error:?}");
    assert_eq!(bench.fake.count("POST"), 7);
}

#[tokio::test]
async fn nzb_files() {
    let bench = Bench::new(&SIZES).await;
    let mut journal = bench.journal.lock().await;
    let parts = [(1, 1), (1, 2), (1, 3), (2, 1), (3, 1), (3, 2), (3, 3)];
    for (known, (file, part)) in (0..).zip(parts) {
        let files = post::nzb_files(&bench.record, &journal);
        assert!(
            matches!(files, Err(PostError::Missing { found, of: 7 }) if found == known),
            "{files:?}"
        );
        let bytes = u64::from(10 * file + part);
        journal.record_ok(file, part, part, bytes).expect("an ok");
    }
    let files = post::nzb_files(&bench.record, &journal).expect("every part");
    let subjects: Vec<&str> = files.iter().map(|file| file.subject.as_str()).collect();
    let expected = [
        "h [1/3] \"h.7z.001\" yEnc (1/3)",
        "h [2/3] \"h.7z.002\" yEnc (1/1)",
        "h [3/3] \"h.7z.003\" yEnc (1/3)",
    ];
    assert_eq!(subjects, expected);
    let mut segments = Vec::new();
    for (file, one) in (1..).zip(&files) {
        for (part, segment) in (1..).zip(&one.segments) {
            assert_eq!(segment.number, part);
            assert_eq!(segment.bytes, u64::from(10 * file + part));
            assert_eq!(segment.message_id, bench.id(file, part, part));
            segments.push((file, part));
        }
    }
    assert_eq!(segments, parts);
}

#[test]
fn plan() {
    assert_eq!(plan::MARGIN, 64 * 1024 * 1024);
    let source = |entry: &str, size| SourceFile {
        path: format!("/m/{entry}").into(),
        entry: entry.to_owned(),
        size,
        id: None,
    };
    let files = [source("Movie/a.mkv", 5_000_000), source("Movie/b.srt", 0)];
    let (volume_size, article_size) = (64 * 16_000, 16_000);
    let archive = pack::archive_bound(&files);
    let recovery = par2::size_bound(archive, volume_size, article_size, 10);
    assert!(archive > 5_000_000 && recovery > 500_000);
    assert_eq!(
        plan::staging_needed(&files, volume_size, article_size, 10),
        archive + recovery + 64 * 1024 * 1024
    );

    let file = |size| PostFile {
        name: "h.7z".to_owned(),
        size,
    };
    assert_eq!(plan::articles(&[], 1000), 0);
    let files = [file(0), file(1), file(1000), file(1001), file(2500)];
    assert_eq!(plan::articles(&files, 1000), 1 + 1 + 1 + 2 + 3);
}
