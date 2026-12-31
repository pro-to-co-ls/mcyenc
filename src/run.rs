//! A run over every folder below the parent.
//!
//! One post at a time: packed into the staging folder, uploaded, checked, its
//! NZB written, marked done. Until then its record, its journal and its
//! staging files stay, and the next run continues it from them.

use std::fmt::Display;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt, StreamExt};
use rustls::ClientConfig;
use tokio::sync::Mutex;
use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;

use crate::config::{self, Config};
use crate::events::{Event, Failure, Stage, Summary};
use crate::ident::Identity;
use crate::log::Log;
use crate::nntp::{self, Conn, NntpError, Pool, PoolEvent, Timing};
use crate::nzb::{self, Nzb};
use crate::pack::{self, PackError};
use crate::par2::{self, Layout, Par2Error};
use crate::post::{self, PostError, Poster};
use crate::state::{Journal, Phase, Record, StateError, Store};
use crate::types::{PostFile, SourceFile, size};
use crate::walk::{self, Found, Listing, RealFs, Walk, WalkError};
use crate::{dirs, names, plan, yenc};

/// The most memory recovery slices take while they are computed.
const RECOVERY_MEMORY: usize = 512 << 20;

/// Why a run ended that was asked to stop.
const CONTINUES: &str = "continues at the next start";

/// What a run needs. The folders are absolute paths and used as they are.
pub struct Setup {
    pub config: Config,
    pub parent: PathBuf,
    pub destination: PathBuf,
    pub staging: PathBuf,
    pub state: PathBuf,
    /// The folder of the settings, which hold passwords.
    pub config_folder: PathBuf,
    pub tls: Arc<ClientConfig>,
    pub timing: Timing,
    /// The bytes that can still be written to a folder that is there.
    pub free_space: FreeSpace,
    pub log: Log,
}

pub type FreeSpace = Arc<dyn Fn(&Path) -> io::Result<u64> + Send + Sync>;

type Events = Arc<dyn Fn(Event) + Send + Sync>;

/// Why a post was not uploaded.
enum Trouble {
    /// It is about this post: it fails, and the next one may work.
    Post(String),
    /// The next one would fail as well: the run ends, and the post continues
    /// at the next start.
    Run(String),
    /// Work off the thread panicked, which ends the run too. The panic hook
    /// has written why to the log.
    Panic,
}

impl Trouble {
    fn post(error: impl Display) -> Trouble {
        Trouble::Post(error.to_string())
    }

    fn run(error: impl Display) -> Trouble {
        Trouble::Run(error.to_string())
    }

    fn reason(self, log: &Log) -> String {
        match (self, log.path()) {
            (Trouble::Post(reason) | Trouble::Run(reason), _) => reason,
            (Trouble::Panic, Some(file)) => format!("internal error, see {}", file.display()),
            (Trouble::Panic, None) => "internal error".to_owned(),
        }
    }

    /// The same, or why the run ends when the staging folder of the post is
    /// away: then the failure says nothing about the post.
    fn unless_away(self, record: &Record) -> Trouble {
        match (&self, find_staging(record)) {
            (Trouble::Post(_), Err(away)) => away,
            _ => self,
        }
    }
}

impl From<StateError> for Trouble {
    fn from(error: StateError) -> Trouble {
        Trouble::run(error)
    }
}

impl From<WalkError> for Trouble {
    fn from(error: WalkError) -> Trouble {
        Trouble::post(error)
    }
}

impl From<PackError> for Trouble {
    fn from(error: PackError) -> Trouble {
        match error {
            PackError::Stopped => Trouble::run(CONTINUES),
            _ => Trouble::post(error),
        }
    }
}

impl From<Par2Error> for Trouble {
    fn from(error: Par2Error) -> Trouble {
        match error {
            Par2Error::Stopped => Trouble::run(CONTINUES),
            Par2Error::Io(_) => Trouble::post(error),
        }
    }
}

impl From<PostError> for Trouble {
    fn from(error: PostError) -> Trouble {
        match error {
            PostError::Stopped => Trouble::run(CONTINUES),
            PostError::Io(_) => Trouble::post(error),
            PostError::Stalled(_)
            | PostError::Refused(_)
            | PostError::Missing { .. }
            | PostError::State(_) => Trouble::run(error),
        }
    }
}

/// The news server of the settings. Without a proxy host there is no proxy.
pub fn server(config: &Config, timing: Timing) -> nntp::Server {
    let (server, proxy) = (config.server.clone(), config.proxy.clone());
    let has_proxy = !proxy.host.is_empty();
    nntp::Server {
        host: server.host,
        port: server.port,
        username: server.username,
        password: server.password,
        proxy: has_proxy.then_some(nntp::Proxy {
            host: proxy.host,
            port: proxy.port,
            username: proxy.username,
            password: proxy.password,
        }),
        timing,
    }
}

/// Logs in once. The error is the whole line to show.
pub async fn login(config: &Config, tls: Arc<ClientConfig>, timing: Timing) -> Result<(), String> {
    match Conn::connect(&server(config, timing), tls).await {
        Ok(conn) => {
            conn.quit().await;
            Ok(())
        }
        Err(NntpError::Refused(line)) => Err(format!("Login refused: {line}")),
        Err(error) => Err(format!("{}: {error}", config.server.host)),
    }
}

/// Continues the posts an earlier run left behind, then uploads every folder
/// below the parent that is a post and not done. `events` must return at
/// once; the last one is `Event::Finished` with the summary.
pub async fn run(
    setup: Setup,
    events: Arc<dyn Fn(Event) + Send + Sync>,
    stop: CancellationToken,
) -> Summary {
    let log = setup.log.clone();
    let mut summary = Summary::default();
    let ended = upload_all(setup, events.clone(), stop, &mut summary).await;
    if let Err(trouble) = ended {
        let reason = trouble.reason(&log);
        log.line(&format!("stopped: {reason}"));
        summary.stopped = Some(reason);
    }
    log.line(&format!(
        "summary: {} uploaded, {} failed, {} already uploaded",
        summary.uploaded,
        summary.failed.len(),
        summary.already
    ));
    events(Event::Finished(summary.clone()));
    summary
}

/// An error is why the run ended before the last folder.
async fn upload_all(
    setup: Setup,
    events: Events,
    stop: CancellationToken,
    summary: &mut Summary,
) -> Result<(), Trouble> {
    check_folders(&setup)?;
    let store = Store::open(&setup.state, &setup.log)?;
    let pool = Some(start_pool(&setup, &events));
    let own = own_folders(&setup).map(|(_, folder)| dirs::resolved(folder));
    let mut run = Run {
        own: own.into(),
        setup,
        events,
        stop,
        store,
        pool,
        summary,
    };
    let ended = run.all().await;
    run.close_pool().await;
    ended
}

/// The folders the program writes to, with their names. Nothing in them is
/// uploaded.
fn own_folders(setup: &Setup) -> [(&'static str, &PathBuf); 4] {
    [
        ("NZB", &setup.destination),
        ("staging", &setup.staging),
        ("state", &setup.state),
        ("config", &setup.config_folder),
    ]
}

/// Those of the own folders that are `root` or in it, as paths that start
/// with `root`, whatever links the settings or `root` go through. The walk
/// and a listing build their paths from `root` and follow no link below it.
fn own_in(own: &[PathBuf], root: &Path) -> Vec<PathBuf> {
    let real = dirs::resolved(root);
    let below = own
        .iter()
        .filter_map(|folder| folder.strip_prefix(&real).ok());
    below.map(|rest| root.join(rest)).collect()
}

/// The parent folder cannot be one of the program's own: the walk leaves
/// those out. A link to it is the parent folder too.
fn check_folders(setup: &Setup) -> Result<(), Trouble> {
    let parent = dirs::resolved(&setup.parent);
    let mut own = own_folders(setup).into_iter();
    match own.find(|(_, folder)| dirs::resolved(folder) == parent) {
        Some((name, _)) => {
            let reason = format!("the {name} folder is the parent folder");
            Err(Trouble::Run(reason))
        }
        None => Ok(()),
    }
}

/// A pool whose events go to the screen, and to the log when they say
/// something new: a server that is down says the same again and again.
fn start_pool(setup: &Setup, events: &Events) -> Pool {
    let (events, log) = (events.clone(), setup.log.clone());
    let logged = std::sync::Mutex::new(String::new());
    let report = move |event| {
        events(match event {
            PoolEvent::Connections { connected, of } => Event::Connections { connected, of },
            PoolEvent::Waiting { seconds, reason } => {
                let mut logged = logged.lock().unwrap_or_else(PoisonError::into_inner);
                if *logged != reason {
                    log.line(&format!("news server: {reason}"));
                    logged.clone_from(&reason);
                }
                Event::Waiting { seconds, reason }
            }
        });
    };
    Pool::start(
        server(&setup.config, setup.timing),
        setup.tls.clone(),
        setup.config.server.connections,
        Arc::new(report),
    )
}

struct Run<'a> {
    setup: Setup,
    /// The folders nothing is uploaded from, as `dirs::resolved` has them: the
    /// program's own, and those of the posts that were in progress at the
    /// start. One of these can be in a staging folder of older settings, and
    /// stays when it cannot be deleted.
    own: Vec<PathBuf>,
    events: Events,
    stop: CancellationToken,
    store: Store,
    /// `None` once a post that failed has halted it. The next one starts
    /// another.
    pool: Option<Pool>,
    summary: &'a mut Summary,
}

impl Run<'_> {
    async fn all(&mut self) -> Result<(), Trouble> {
        let records = self.store.in_progress()?;
        let folders = records.iter().map(|record| dirs::resolved(&record.folder));
        self.own.extend(folders);
        let tried = self.continue_posts(records).await?;
        let parent = self.setup.parent.clone();
        let own = own_in(&self.own, &parent);
        let mut walk = Walk::new(RealFs, parent, own, self.store.done());
        loop {
            self.go_on()?;
            let next = move || Ok::<_, Trouble>((walk.next(), walk));
            let found;
            (found, walk) = off_thread(next).await?;
            match found {
                None => return Ok(()),
                // Counted when it was continued.
                Some(Found::Done(path) | Found::Post(path) | Found::Failed { path, .. })
                    if tried.contains(&path) => {}
                Some(Found::Done(_)) => {
                    self.summary.already += 1;
                    self.send(Event::Skipped);
                }
                Some(Found::Failed { path, reason }) => self.failed(path, reason),
                Some(Found::Post(path)) => {
                    let ended = self.new_post(path.clone()).await;
                    self.settle(path, ended)?;
                }
            }
        }
    }

    /// An error once the run is asked to stop.
    fn go_on(&self) -> Result<(), Trouble> {
        if self.stop.is_cancelled() {
            return Err(Trouble::run(CONTINUES));
        }
        Ok(())
    }

    /// Finishes what an earlier run began, and gives the folders of these
    /// posts, uploaded or failed. The rest is deleted: of a post that is done
    /// nothing but its files is left, and the folder of one that cannot be
    /// continued is new to the walk. So is the folder of one that failed and
    /// cannot be deleted: it would fail again at every start.
    async fn continue_posts(&mut self, records: Vec<Record>) -> Result<Vec<PathBuf>, Trouble> {
        let mut tried = Vec::new();
        for record in records {
            self.go_on()?;
            let is_done = self.store.is_done(&record.source);
            let is_packed = !is_done && record.phase == Phase::Posting;
            if is_packed && has_volumes(&record) && has_this_layout(&record) {
                // The folder may be gone by now. The archive is a little larger
                // than its files were.
                let bytes = volumes(&record).iter().map(|volume| volume.size).sum();
                self.started("continued", &record, bytes);
                let ended = self.post(&record, bytes).await;
                let ended = self.clean_up(&record, ended).await;
                let is_stuck = ended.is_err() && self.store.is_in_progress(&record.hash);
                self.settle(record.source.clone(), ended)?;
                if !is_stuck {
                    tried.push(record.source);
                }
            } else {
                self.delete(&record).await?;
                if is_packed {
                    self.left_on_server(&record.hash);
                }
            }
        }
        Ok(tried)
    }

    async fn new_post(&mut self, source: PathBuf) -> Result<(), Trouble> {
        let listing = self.list(source.clone()).await?;
        let bytes = listing.bytes;
        let mut record = self.new_record(source, &listing)?;
        self.check_space(&record, &listing.files).await?;
        // A large folder takes a while to list.
        self.go_on()?;
        self.store.save(&record)?;
        self.started("started", &record, bytes);
        let ended = self.pack_and_post(&mut record, listing).await;
        self.clean_up(&record, ended).await
    }

    /// The files of a post, without those in an own folder that is in the post.
    /// One that has the post in it changes nothing.
    async fn list(&self, source: PathBuf) -> Result<Listing, Trouble> {
        let own = self.own.clone();
        off_thread(move || {
            let own = own_in(&own, &source);
            let mut listing = walk::list(&source)?;
            let is_own = |file: &SourceFile| own.iter().any(|folder| file.path.starts_with(folder));
            listing.files.retain(|file| !is_own(file));
            if listing.files.is_empty() {
                return Err(WalkError::Empty(source));
            }
            listing.bytes = listing.files.iter().map(|file| file.size).sum();
            Ok(listing)
        })
        .await
    }

    fn new_record(&self, source: PathBuf, listing: &Listing) -> Result<Record, Trouble> {
        let identity = new_identity()?;
        let config::Post {
            groups,
            article_size,
            recovery_percent,
        } = self.setup.config.post.clone();
        let paths = listing.files.iter().map(|file| file.path.clone());
        Ok(Record {
            source,
            name: listing.name.clone(),
            paths: paths.collect(),
            folder: self.setup.staging.join(&identity.hash),
            hash: identity.hash,
            password: identity.password,
            poster: identity.poster,
            secret: identity.secret,
            groups,
            article_size,
            volume_size: pack::volume_size(pack::archive_bound(&listing.files), article_size),
            recovery_percent,
            phase: Phase::Packing,
            files: Vec::new(),
            created: now(),
        })
    }

    async fn check_space(&self, record: &Record, files: &[SourceFile]) -> Result<(), Trouble> {
        let needed = plan::staging_needed(
            files,
            record.volume_size,
            record.article_size,
            record.recovery_percent,
        );
        let (staging, free_space) = (self.setup.staging.clone(), self.setup.free_space.clone());
        let free = off_thread(move || {
            let free = dirs::create_private(&staging).and_then(|()| free_space(&staging));
            // Every post is packed there.
            free.map_err(|error| Trouble::Run(at(&staging, error)))
        });
        let free = free.await?;
        if free < needed {
            let (needed, free) = (size(needed), size(free));
            let reason = format!("needs {needed} free in staging, {free} available");
            return Err(Trouble::Post(reason));
        }
        Ok(())
    }

    async fn pack_and_post(
        &mut self,
        record: &mut Record,
        listing: Listing,
    ) -> Result<(), Trouble> {
        let bytes = listing.bytes;
        let packed = self.pack(record, listing).await;
        record.files = packed.map_err(|trouble| trouble.unless_away(record))?;
        let recovery = recovery_layout(record).files.into_iter();
        record.files.extend(recovery.map(|file| PostFile {
            name: file.name,
            size: file.size,
        }));
        record.phase = Phase::Posting;
        self.store.save(record)?;
        self.post(record, bytes).await
    }

    /// Writes the archive and gives its volumes.
    async fn pack(&self, record: &Record, listing: Listing) -> Result<Vec<PostFile>, Trouble> {
        let dir = record.folder.clone();
        let (hash, password) = (record.hash.clone(), record.password.clone());
        let volume_size = record.volume_size;
        let (events, stop) = (self.events.clone(), self.stop.clone());
        off_thread(move || {
            let made = dirs::create_private(&dir);
            made.map_err(|error| Trouble::Post(at(&dir, error)))?;
            let is_stopped = AtomicBool::new(stop.is_cancelled());
            let progress = |done| {
                events(Event::Progress {
                    stage: Stage::Packing,
                    done,
                    of: listing.bytes,
                });
                is_stopped.store(stop.is_cancelled(), Ordering::Relaxed);
            };
            let ctl = pack::Ctl {
                stop: &is_stopped,
                progress: &progress,
            };
            let files = &listing.files;
            let volumes = pack::pack(files, &password, &dir, &hash, volume_size, &ctl)?;
            Ok::<_, Trouble>(volumes)
        })
        .await
    }

    /// Uploads what the server does not have yet of a packed post, writes its
    /// NZB and marks it done.
    async fn post(&mut self, record: &Record, bytes: u64) -> Result<(), Trouble> {
        let journal = Mutex::new(self.store.journal(&record.hash)?);
        // Of this post alone: a failure cancels it too.
        let stop = self.stop.child_token();
        let start = || start_pool(&self.setup, &self.events);
        let uploaded = upload(
            &Poster {
                pool: self.pool.get_or_insert_with(start),
                record,
                journal: &journal,
                dir: &record.folder,
                events: &*self.events,
                log: &self.setup.log,
                stop: &stop,
            },
            &self.events,
        )
        .await
        .map_err(|trouble| trouble.unless_away(record));
        let journal = journal.into_inner();
        if let Err(Trouble::Post(_)) = uploaded {
            if is_on_server(record, &journal) {
                self.left_on_server(&record.hash);
            }
            // The failure may have halted it.
            self.close_pool().await;
        }
        uploaded?;
        let nzb = Nzb {
            title: record.name.clone(),
            password: record.password.clone(),
            poster: record.poster.clone(),
            date: now(),
            groups: record.groups.clone(),
            files: post::nzb_files(record, &journal)?,
        };
        drop(journal);
        self.finish(record, nzb, bytes).await
    }

    async fn finish(&mut self, record: &Record, nzb: Nzb, bytes: u64) -> Result<(), Trouble> {
        let destination = self.setup.destination.clone();
        let (hash, paths) = (record.hash.clone(), record.paths.clone());
        off_thread(move || {
            let written = nzb::write(&destination, &hash, &nzb, &paths);
            written.map_err(|error| Trouble::Run(at(&destination, error)))
        })
        .await?;
        self.store.mark_done(&record.source, &record.hash, now())?;
        self.summary.uploaded += 1;
        let path = record.source.clone();
        self.forget_failure(&path);
        self.log(&format!("done {} {}", record.hash, path.display()));
        self.send(Event::PostDone {
            path,
            hash: record.hash.clone(),
            bytes,
        });
        self.delete(record).await
    }

    /// Leaves nothing of a post that failed, for the reason it failed. One
    /// that continues at the next start keeps everything.
    async fn clean_up(&self, record: &Record, ended: Result<(), Trouble>) -> Result<(), Trouble> {
        if let Err(Trouble::Post(_)) = ended
            && let Err(trouble) = self.delete(record).await
        {
            self.log(&trouble.reason(&self.setup.log));
        }
        ended
    }

    /// Notes a post that failed. What ends the run is handed on.
    fn settle(&mut self, source: PathBuf, ended: Result<(), Trouble>) -> Result<(), Trouble> {
        match ended {
            Err(Trouble::Post(reason)) => {
                self.failed(source, reason);
                Ok(())
            }
            ended => ended,
        }
    }

    /// Deletes the files of a post, then its record. Nothing else knows of the
    /// files: when they cannot be deleted the record stays, and a later start
    /// tries again. Files that are away with the whole staging folder are not
    /// deleted, and end the run.
    async fn delete(&self, record: &Record) -> Result<(), Trouble> {
        find_staging(record)?;
        let folder = record.folder.clone();
        let deleted = off_thread(move || {
            Ok::<_, Trouble>(match fs::remove_dir_all(&folder) {
                Err(error) if error.kind() != ErrorKind::NotFound => Err(at(&folder, error)),
                _ => Ok(()),
            })
        });
        match deleted.await? {
            Ok(()) => Ok(self.store.remove(&record.hash)?),
            Err(line) => {
                self.log(&line);
                Ok(())
            }
        }
    }

    /// Its connections say goodbye, if there is one.
    async fn close_pool(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.close().await;
        }
    }

    fn started(&self, how: &str, record: &Record, bytes: u64) {
        let path = record.source.clone();
        self.log(&format!("{how} {} {}", record.hash, path.display()));
        self.send(Event::PostStarted { path, bytes });
    }

    fn failed(&mut self, path: PathBuf, reason: String) {
        self.log(&format!("failed {}: {reason}", path.display()));
        self.forget_failure(&path);
        self.summary.failed.push(Failure {
            path: path.clone(),
            reason: reason.clone(),
        });
        self.send(Event::PostFailed { path, reason });
    }

    /// An older post of the folder may have failed in this run. The summary
    /// says what came of the last one.
    fn forget_failure(&mut self, path: &Path) {
        self.summary.failed.retain(|failure| failure.path != path);
    }

    /// Nothing can take back what was posted, and no NZB will name it.
    fn left_on_server(&self, hash: &str) {
        self.log(&format!("articles of {hash} stay on the server"));
    }

    fn log(&self, line: &str) {
        self.setup.log.line(line);
    }

    fn send(&self, event: Event) {
        (self.events)(event);
    }
}

/// Uploads the volumes while the recovery files are made, then those, and
/// checks that the server has all of it.
async fn upload(poster: &Poster<'_>, events: &Events) -> Result<(), Trouble> {
    let volumes = volumes(poster.record).len();
    let mut both = FuturesUnordered::from_iter([
        async { Ok(poster.upload(0..volumes).await?) }.boxed(),
        make_recovery_files(poster, events).boxed(),
    ]);
    let mut done = Ok(());
    while let Some(one) = both.next().await {
        // The other one ends early then, and the first failure counts.
        if one.is_err() {
            poster.stop.cancel();
        }
        done = done.and(one);
    }
    done?;
    poster.upload(volumes..poster.record.files.len()).await?;
    Ok(poster.check().await?)
}

/// Computes the recovery files of a post, unless they are all there.
async fn make_recovery_files(poster: &Poster<'_>, events: &Events) -> Result<(), Trouble> {
    let volumes = volumes(poster.record).to_vec();
    let layout = recovery_layout(poster.record);
    let dir = poster.dir.to_owned();
    let (events, stop) = (events.clone(), poster.stop.clone());
    off_thread(move || {
        if par2::complete(&dir, &layout) {
            return Ok(());
        }
        let is_stopped = AtomicBool::new(stop.is_cancelled());
        let progress = |done, of| {
            events(Event::Progress {
                stage: Stage::Recovery,
                done,
                of,
            });
            is_stopped.store(stop.is_cancelled(), Ordering::Relaxed);
        };
        let ctl = par2::Ctl {
            stop: &is_stopped,
            progress: &progress,
            memory: RECOVERY_MEMORY,
        };
        par2::create(&dir, &volumes, &layout, &ctl)
    })
    .await
}

/// Does what waits for the disk away from the threads the connections run on.
/// A panic in it says nothing about the post: the run stops.
async fn off_thread<T, E>(
    work: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<T, Trouble>
where
    T: Send + 'static,
    E: Send + 'static,
    Trouble: From<E>,
{
    let done = spawn_blocking(work).await;
    Ok(done.map_err(|_| Trouble::Panic)??)
}

/// The archive's part of the files of a post. They come first.
fn volumes(record: &Record) -> &[PostFile] {
    let is_volume = |file: &&PostFile| !names::is_recovery(&file.name);
    let count = record.files.iter().take_while(is_volume).count();
    &record.files[..count]
}

fn recovery_layout(record: &Record) -> Layout {
    par2::layout(
        &record.hash,
        volumes(record),
        record.volume_size,
        record.article_size,
        record.recovery_percent,
    )
}

/// An error when the staging folder a post was packed into is not there, like
/// one on a disk that is not connected. The files of the post are away with
/// it, and only the record knows of them.
fn find_staging(record: &Record) -> Result<(), Trouble> {
    match record.folder.parent().filter(|staging| !staging.exists()) {
        Some(away) => {
            let reason = format!("staging folder not there: {}", away.display());
            Err(Trouble::Run(reason))
        }
        None => Ok(()),
    }
}

/// Whether every volume of the archive is there with its size.
fn has_volumes(record: &Record) -> bool {
    volumes(record).iter().all(|volume| {
        fs::metadata(record.folder.join(&volume.name))
            .is_ok_and(|on_disk| on_disk.len() == volume.size)
    })
}

/// Whether the recovery files in a record are the ones made for its volumes.
/// A record of a version that cut them another way has others: to continue
/// it would write the new files over the ones its articles came from.
fn has_this_layout(record: &Record) -> bool {
    let recorded = &record.files[volumes(record).len()..];
    let made = recovery_layout(record).files;
    let recorded = recorded.iter().map(|file| (&file.name, file.size));
    recorded.eq(made.iter().map(|file| (&file.name, file.size)))
}

/// Whether the server took any article of the post.
fn is_on_server(record: &Record, journal: &Journal) -> bool {
    (1..).zip(&record.files).any(|(number, file)| {
        let mut parts = 1..=yenc::parts(file.size, record.article_size);
        parts.any(|part| journal.ok(number, part).is_some())
    })
}

/// From the system's random source, or not at all.
fn new_identity() -> Result<Identity, Trouble> {
    let mut drawn = Ok(());
    let identity = Identity::random(&mut |bytes| drawn = drawn.and(getrandom::fill(bytes)));
    drawn.map_err(Trouble::run)?;
    Ok(identity)
}

/// An error with the path it is about.
fn at(path: &Path, error: io::Error) -> String {
    format!("{}: {error}", path.display())
}

/// Seconds since the epoch.
fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}
