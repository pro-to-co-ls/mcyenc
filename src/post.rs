//! Uploading and checking one post.
//!
//! Every message ID that is settled gets a line in the journal, so the next
//! run continues one that ended at any point. An ID without a line may have
//! been posted: it is posted again as it is, a server that has it refuses it,
//! and `STAT` finds it. A part gets another ID only after the server said that
//! it does not have the last one. An article that comes in after that answer
//! leaves the part there twice, and the NZB names the later one.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::{StreamExt, stream};
use tokio::sync::Mutex;
use tokio::task::spawn_blocking;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::events::{Event, Stage};
use crate::log::Log;
use crate::nntp::{Article, Backoff, Pool, Posted, Stalled};
use crate::nzb::{NzbFile, Segment};
use crate::state::{Journal, Record, StateError};
use crate::types::{PostFile, grouped};
use crate::{ident, plan, yenc};

/// A part refused this often in a row fails the post.
const ATTEMPTS: u32 = 10;

/// How often a check posts what is missing again before it gives up.
const REPOSTS: u32 = 2;

/// How often a check asks again for what is not there before that is missing.
const ASKS_AGAIN: usize = 2;

/// Why a post did not get further. Its journal has what was reached.
#[derive(Debug, thiserror::Error)]
pub enum PostError {
    #[error("stopped")]
    Stopped,
    /// The server took nothing for too long. Holds the last error or refusal.
    #[error("{0}")]
    Stalled(String),
    /// The server refused a part again and again, the last time with this
    /// line.
    #[error("{0}")]
    Refused(String),
    /// The server took every article and does not have them all.
    #[error("{} of {} articles found", grouped(*found), grouped(*of))]
    Missing { found: u64, of: u64 },
    /// A staging file could not be read.
    #[error("{0}")]
    Io(#[from] io::Error),
    /// The journal could not be written.
    #[error("{0}")]
    State(#[from] StateError),
}

/// A part of one of the post's files, both counted from 1.
#[derive(Clone, Copy)]
struct Place {
    file: u32,
    part: u32,
}

impl Place {
    fn post_file(self, record: &Record) -> &PostFile {
        &record.files[self.file as usize - 1]
    }

    fn subject(self, record: &Record) -> String {
        let file = self.post_file(record);
        let parts = yenc::parts(file.size, record.article_size);
        let files = record.files.len() as u32;
        ident::subject(&record.hash, self.file, files, &file.name, self.part, parts)
    }

    fn message_id(self, record: &Record, attempt: u32) -> String {
        ident::message_id(&record.secret, self.file, self.part, attempt)
    }
}

/// Every part of these files, in posting order. `files` are indexes into
/// `record.files`.
fn places(record: &Record, files: Range<usize>) -> impl Iterator<Item = Place> {
    files.flat_map(|index| {
        let parts = yenc::parts(record.files[index].size, record.article_size);
        let file = index as u32 + 1;
        (1..=parts).map(move |part| Place { file, part })
    })
}

/// Posts the staging files of one post and checks that the server has them.
pub struct Poster<'a> {
    pub pool: &'a Pool,
    pub record: &'a Record,
    pub journal: &'a Mutex<Journal>,
    /// The staging folder of this post.
    pub dir: &'a Path,
    /// Must return at once.
    pub events: &'a (dyn Fn(Event) + Send + Sync),
    pub log: &'a Log,
    /// Ends the work, and halts the pool for good: articles being sent still
    /// get their answer, nothing else is waited for.
    pub stop: &'a CancellationToken,
}

impl Poster<'_> {
    /// Posts every part of these files that has no ok yet, as many at a time
    /// as the pool has connections. `files` are indexes into `record.files`.
    pub async fn upload(&self, files: Range<usize>) -> Result<(), PostError> {
        let (parts, taken) = self.left(files).await;
        self.report(Stage::Uploading, taken.load(Ordering::Relaxed));
        // Also cancelled by the first failure: what is being sent then gets
        // its answer, and nothing more is started.
        let end = self.stop.child_token();
        let to_start = parts.into_iter().take_while(|_| !end.is_cancelled());
        let mut sending = stream::iter(to_start)
            .map(|place| self.post(place, &end, &taken))
            .buffer_unordered(self.pool.size().into());
        let mut posting = pin!(self.halting(async {
            let mut posted = Ok(());
            while let Some(result) = sending.next().await {
                // A part the stop cut off is no failure, and hides none.
                if matches!(result, Err(PostError::Stopped)) {
                    continue;
                }
                if result.is_err() {
                    end.cancel();
                }
                posted = posted.and(result);
            }
            posted
        }));
        // Beside the posting and not between two steps of it: the journal's
        // lock goes to whoever asked first, and a part that is not polled
        // would never give it back.
        let posted = tokio::select! {
            posted = &mut posting => posted,
            error = self.keep_syncing() => {
                end.cancel();
                // A part may have failed before the journal did.
                posting.await.and(Err(error))
            }
        };
        let synced = self.sync().await;
        posted.and(synced)?;
        if self.stop.is_cancelled() {
            return Err(PostError::Stopped);
        }
        Ok(())
    }

    /// Waits, then asks the server for every article of the post. What it
    /// does not have is posted again under a new ID and asked for again,
    /// twice at most. A server that has none of them is not showing any, and
    /// nothing is posted again.
    pub async fn check(&self) -> Result<(), PostError> {
        let checked = self.check_and_repost().await;
        let synced = self.sync().await;
        checked.and(synced)
    }

    async fn check_and_repost(&self) -> Result<(), PostError> {
        let files = 0..self.record.files.len();
        let mut parts: Vec<Place> = places(self.record, files.clone()).collect();
        let of = parts.len() as u64;
        self.report(Stage::Checking, 0);
        let mut reposts = 0;
        loop {
            // Asking changes nothing on the server or in the journal, so it
            // can end anywhere.
            let asking = self.missing(parts, of);
            let Some(missing) = self.stop.run_until_cancelled(asking).await else {
                self.pool.halt();
                return Err(PostError::Stopped);
            };
            parts = missing?;
            if parts.is_empty() {
                return Ok(());
            }
            let found = of - parts.len() as u64;
            // Later there is always one: what an earlier round found.
            if found == 0 {
                return Err(PostError::Missing { found, of });
            }
            self.take_back(&parts).await?;
            if reposts == REPOSTS {
                return Err(PostError::Missing { found, of });
            }
            reposts += 1;
            let (hash, count) = (&self.record.hash, grouped(parts.len() as u64));
            let of = grouped(of);
            self.log.line(&format!(
                "repost {hash}: {count} of {of} articles not found"
            ));
            // These are the parts without an ok now.
            self.upload(files.clone()).await?;
        }
    }

    /// Does `work`, and halts the pool once `stop` is cancelled: what waits
    /// there for a connection ends, what is being sent gets its answer.
    async fn halting<T>(&self, work: impl Future<Output = T>) -> T {
        let mut work = pin!(work);
        tokio::select! {
            biased;
            () = self.stop.cancelled() => self.pool.halt(),
            done = &mut work => return done,
        }
        work.await
    }

    /// Why the pool gave no answer: the stop, which halted it, or a stall.
    fn no_answer(&self, Stalled(last): Stalled) -> PostError {
        if self.stop.is_cancelled() {
            PostError::Stopped
        } else {
            PostError::Stalled(last)
        }
    }

    /// Whether the server has this article.
    async fn stat(&self, message_id: String) -> Result<bool, PostError> {
        let answer = self.pool.stat(message_id).await;
        answer.map_err(|stalled| self.no_answer(stalled))
    }

    /// The parts of these files without an ok, and how many parts of the
    /// whole post have one.
    async fn left(&self, files: Range<usize>) -> (Vec<Place>, AtomicU64) {
        let journal = self.journal.lock().await;
        let is_left = |place: &Place| journal.ok(place.file, place.part).is_none();
        let left = places(self.record, files).filter(is_left).collect();
        let all = places(self.record, 0..self.record.files.len());
        let taken = all.filter(|place| !is_left(place)).count();
        (left, AtomicU64::new(taken as u64))
    }

    /// Posts a part under one ID after the other until the server has it, or
    /// until `end`. `taken` counts the parts of the post the server has.
    async fn post(
        &self,
        place: Place,
        end: &CancellationToken,
        taken: &AtomicU64,
    ) -> Result<(), PostError> {
        let Place { file, part } = place;
        let mut backoff = Backoff::new(&self.pool.timing());
        // The next wait. Whether `end` cut it off.
        let mut is_cut_off = async || {
            let wait = sleep(backoff.next());
            end.run_until_cancelled(wait).await.is_none()
        };
        let mut refusals = 0;
        loop {
            let attempt = self.journal.lock().await.attempt(file, part);
            let (article, source_bytes) = self.article(place, attempt).await?;
            let bytes = article.body.len() as u64;
            let posted = self.pool.post(article).await;
            let posted = posted.map_err(|stalled| self.no_answer(stalled))?;
            let is_lost = posted == Posted::Lost;
            let (is_taken, line) = match posted {
                Posted::Reply(reply) => (reply.code == 240, reply.line),
                Posted::Lost => (false, "connection lost".to_owned()),
            };
            // The article can still be on its way: a server that is asked at
            // once says no and has it a moment later. Cut off here, the ID
            // stays open, and the next start finds out.
            if is_lost && is_cut_off().await {
                return Ok(());
            }
            // A refusal can mean that the server has the article already.
            let message_id = place.message_id(self.record, attempt);
            if is_taken || self.stat(message_id).await? {
                self.journal
                    .lock()
                    .await
                    .record_ok(file, part, attempt, bytes)?;
                if is_taken {
                    (self.events)(Event::Sent {
                        bytes: source_bytes,
                    });
                }
                let done = taken.fetch_add(1, Ordering::Relaxed) + 1;
                self.report(Stage::Uploading, done);
                return Ok(());
            }
            self.journal.lock().await.record_no(file, part, attempt)?;
            refusals += 1;
            if refusals == ATTEMPTS {
                return Err(PostError::Refused(line));
            }
            if !is_lost && is_cut_off().await {
                return Ok(());
            }
        }
    }

    /// The article of one attempt at a part, and how many bytes of the file
    /// it holds.
    async fn article(&self, place: Place, attempt: u32) -> Result<(Article, u64), PostError> {
        let record = self.record;
        let file = place.post_file(record).clone();
        let path = self.dir.join(&file.name);
        let article_size = record.article_size;
        let offset = u64::from(place.part - 1) * article_size;
        let size = article_size.min(file.size - offset);
        // Reading waits for the disk and encoding takes the processor: both
        // stay off the threads the connections run on.
        let encoding = spawn_blocking(move || {
            let data = read(&path, offset, size)?;
            Ok::<_, io::Error>(yenc::encode(&yenc::Part {
                name: &file.name,
                file_size: file.size,
                number: place.part,
                total: yenc::parts(file.size, article_size),
                offset,
                data: &data,
            }))
        });
        let article = Article {
            from: record.poster.clone(),
            groups: record.groups.clone(),
            subject: place.subject(record),
            message_id: place.message_id(record, attempt),
            body: encoding.await.map_err(io::Error::from)??,
        };
        Ok((article, size))
    }

    /// Waits and asks the server for these parts of the `of` parts of the
    /// post, and again for those that are not there: it can show an article
    /// late. Gives the ones it does not have. All others are known to be
    /// there.
    async fn missing(&self, mut parts: Vec<Place>, of: u64) -> Result<Vec<Place>, PostError> {
        let timing = self.pool.timing();
        let mut wait = timing.check_wait;
        for _ in 0..=ASKS_AGAIN {
            sleep(wait).await;
            parts = self.not_there(parts, of).await?;
            if parts.is_empty() {
                break;
            }
            wait = timing.recheck;
        }
        Ok(parts)
    }

    /// Asks for these parts once.
    async fn not_there(&self, parts: Vec<Place>, of: u64) -> Result<Vec<Place>, PostError> {
        let mut found = of - parts.len() as u64;
        let mut missing = Vec::new();
        let mut answers = stream::iter(parts)
            .map(async |place| (place, self.is_there(place).await))
            .buffer_unordered(self.pool.size().into());
        while let Some((place, is_there)) = answers.next().await {
            if is_there? {
                found += 1;
                self.report(Stage::Checking, found);
            } else {
                missing.push(place);
            }
        }
        Ok(missing)
    }

    /// Whether the server has the article a part has an ok for.
    async fn is_there(&self, place: Place) -> Result<bool, PostError> {
        let ok = self.journal.lock().await.ok(place.file, place.part);
        let Some((attempt, _)) = ok else {
            return Ok(false);
        };
        self.stat(place.message_id(self.record, attempt)).await
    }

    /// Takes back the ok of parts that are missing.
    async fn take_back(&self, parts: &[Place]) -> Result<(), PostError> {
        let mut journal = self.journal.lock().await;
        for &Place { file, part } in parts {
            if let Some((attempt, _)) = journal.ok(file, part) {
                journal.record_no(file, part, attempt)?;
            }
        }
        Ok(())
    }

    fn report(&self, stage: Stage, done: u64) {
        let of = plan::articles(&self.record.files, self.record.article_size);
        (self.events)(Event::Progress { stage, done, of });
    }

    async fn sync(&self) -> Result<(), PostError> {
        Ok(self.journal.lock().await.sync()?)
    }

    /// Puts the journal on disk again and again, until that fails.
    async fn keep_syncing(&self) -> PostError {
        loop {
            sleep(self.pool.timing().sync).await;
            if let Err(error) = self.sync().await {
                return error;
            }
        }
    }
}

/// Reads `size` bytes of a file. An error names the file.
fn read(path: &Path, offset: u64, size: u64) -> io::Result<Vec<u8>> {
    let mut data = vec![0; size as usize];
    File::open(path)
        .and_then(|mut file| {
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut data)
        })
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))?;
    Ok(data)
}

/// The files of the post for its NZB. A part without an ok is an article that
/// was not found.
pub fn nzb_files(record: &Record, journal: &Journal) -> Result<Vec<NzbFile>, PostError> {
    let segment = |place: Place| {
        let (attempt, bytes) = journal.ok(place.file, place.part)?;
        Some(Segment {
            number: place.part,
            bytes,
            message_id: place.message_id(record, attempt),
        })
    };
    let file = |index| {
        let first = Place {
            file: index as u32 + 1,
            part: 1,
        };
        let segments = places(record, index..index + 1).map(segment);
        Some(NzbFile {
            subject: first.subject(record),
            segments: segments.collect::<Option<_>>()?,
        })
    };
    let all = 0..record.files.len();
    let files: Option<Vec<NzbFile>> = all.clone().map(file).collect();
    files.ok_or_else(|| {
        let is_found = |place: &Place| journal.ok(place.file, place.part).is_some();
        PostError::Missing {
            found: places(record, all.clone()).filter(is_found).count() as u64,
            of: places(record, all).count() as u64,
        }
    })
}
