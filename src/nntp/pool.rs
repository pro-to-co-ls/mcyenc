//! A pool of connections that keeps posting through outages.
//!
//! Every worker keeps one connection and takes jobs from one queue. A job
//! that cannot be done stays in the queue, however often connecting fails,
//! until the server has taken nothing for `Timing::stall`: then the pool is
//! stalled for good and every call ends with that. `Pool::halt` empties the
//! queue sooner, and lets the workers finish what they have.

use std::collections::VecDeque;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rustls::ClientConfig;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::sync::CancellationToken;

use super::{Article, Backoff, Conn, NntpError, Reply, Server, Timing, seconds};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolEvent {
    /// Sent when the number changes.
    Connections { connected: u16, of: u16 },
    /// Sent after every failure of a connection, also while others are up:
    /// when it is tried again, and why it failed.
    Waiting { seconds: u64, reason: String },
}

/// What became of an article.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Posted {
    /// The server's answer: 240 took it, anything else did not.
    Reply(Reply),
    /// The connection broke after `POST` was sent: the server may have the
    /// article or not.
    Lost,
}

/// The server took nothing for `Timing::stall`, or the pool was halted. Holds
/// the last error or refusal, which after a halt is not why the call ended.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Stalled(pub String);

type Events = Arc<dyn Fn(PoolEvent) + Send + Sync>;

/// Dropping it closes the connections without a goodbye.
pub struct Pool {
    shared: Arc<Shared>,
    tasks: JoinSet<()>,
}

/// A job that is dropped ends its call with `Stalled`.
enum Job {
    Post(Article, oneshot::Sender<Posted>),
    Stat(String, oneshot::Sender<bool>),
}

struct Shared {
    server: Server,
    tls: Arc<ClientConfig>,
    size: u16,
    events: Events,
    jobs: Mutex<Jobs>,
    /// A job came into the queue.
    arrived: Notify,
    /// How many connections are up. Held while the number is sent, so the
    /// last one sent is the right one.
    connected: Mutex<u16>,
    /// The workers say goodbye and end.
    stop: CancellationToken,
}

struct Jobs {
    queue: VecDeque<Job>,
    /// Jobs in the queue and with a worker.
    open: usize,
    /// When the stall clock started.
    since: Instant,
    /// The last error or refusal.
    last: String,
    /// Stalled or halted: no job comes into the queue any more.
    is_closed: bool,
}

impl Jobs {
    /// Ends the calls no worker has started on, and every later one.
    fn close(&mut self) {
        self.is_closed = true;
        self.open -= self.queue.len();
        self.queue.clear();
    }
}

/// A holder that panicked left nothing half changed, so its poison is ignored.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Pool {
    /// Starts connecting. Has to be called inside a tokio runtime. `events`
    /// must return at once.
    pub fn start(
        server: Server,
        tls: Arc<ClientConfig>,
        connections: u16,
        events: Arc<dyn Fn(PoolEvent) + Send + Sync>,
    ) -> Pool {
        let shared = Arc::new(Shared::new(server, tls, connections, events));
        let mut tasks = JoinSet::new();
        for _ in 0..connections {
            tasks.spawn(worker(shared.clone()));
        }
        tasks.spawn(watcher(shared.clone()));
        Pool { shared, tasks }
    }

    /// Posts an article. A call that is dropped may still post it.
    ///
    /// `Err` after `halt`: the article was not sent, and will not be. One
    /// that was being sent gets its real answer. Only when the server then
    /// takes nothing until the pool stalls does it end with `Err` too.
    pub async fn post(&self, article: Article) -> Result<Posted, Stalled> {
        self.call(|answer| Job::Post(article, answer)).await
    }

    /// Whether the server has the article.
    ///
    /// `Err` after `halt`: the server did not say, and is not asked again.
    pub async fn stat(&self, message_id: String) -> Result<bool, Stalled> {
        self.call(|answer| Job::Stat(message_id, answer)).await
    }

    async fn call<T>(&self, job: impl FnOnce(oneshot::Sender<T>) -> Job) -> Result<T, Stalled> {
        let (answer, answered) = oneshot::channel();
        self.shared.open();
        self.shared.put(job(answer));
        match answered.await {
            Ok(answer) => Ok(answer),
            Err(_) => Err(Stalled(lock(&self.shared.jobs).last.clone())),
        }
    }

    /// How many connections it was started with.
    pub fn size(&self) -> u16 {
        self.shared.size
    }

    pub fn timing(&self) -> Timing {
        self.shared.server.timing
    }

    /// For a stop of the whole run: what no worker has started is not
    /// started any more. Those calls end at once with `Err`, and so does every
    /// later one, for good. What a worker has started it finishes. The
    /// connections stay up until `close`.
    pub fn halt(&self) {
        lock(&self.shared.jobs).close();
    }

    /// Says goodbye on every connection that is up.
    pub async fn close(mut self) {
        self.shared.stop.cancel();
        while self.tasks.join_next().await.is_some() {}
    }
}

/// Ends the pool when the server takes nothing for too long.
async fn watcher(shared: Arc<Shared>) {
    shared.stop.run_until_cancelled(shared.stall()).await;
    shared.stop.cancel();
}

/// Keeps one connection and does jobs on it until the pool ends.
async fn worker(shared: Arc<Shared>) {
    let mut conn = None;
    shared
        .stop
        .run_until_cancelled(shared.work(&mut conn))
        .await;
    if let Some(conn) = conn {
        conn.quit().await;
        shared.count(-1);
    }
}

impl Shared {
    fn new(server: Server, tls: Arc<ClientConfig>, size: u16, events: Events) -> Shared {
        Shared {
            server,
            tls,
            size,
            events,
            jobs: Mutex::new(Jobs {
                queue: VecDeque::new(),
                open: 0,
                since: Instant::now(),
                last: NntpError::Timeout.to_string(),
                is_closed: false,
            }),
            arrived: Notify::new(),
            connected: Mutex::new(0),
            stop: CancellationToken::new(),
        }
    }

    /// One job more. The first after an idle time starts the stall clock.
    fn open(&self) {
        let mut jobs = lock(&self.jobs);
        if jobs.open == 0 {
            jobs.since = Instant::now();
        }
        jobs.open += 1;
    }

    /// Puts a job into the queue, a new one or one that has to be tried
    /// again. A closed queue drops it.
    fn put(&self, job: Job) {
        let mut jobs = lock(&self.jobs);
        if jobs.is_closed {
            jobs.open -= 1;
        } else {
            jobs.queue.push_back(job);
            self.arrived.notify_one();
        }
    }

    /// One job less. `refusal` is why the server did not take it.
    fn settle(&self, refusal: Option<String>) {
        let mut jobs = lock(&self.jobs);
        jobs.open -= 1;
        match refusal {
            Some(reason) => jobs.last = reason,
            None => jobs.since = Instant::now(),
        }
    }

    /// Returns when jobs were open and nothing was taken for too long.
    async fn stall(&self) {
        let stall = self.server.timing.stall;
        let mut end = Instant::now() + stall;
        loop {
            sleep_until(end).await;
            let now = Instant::now();
            let mut jobs = lock(&self.jobs);
            if jobs.open == 0 {
                jobs.since = now;
            }
            end = jobs.since + stall;
            if end <= now {
                jobs.close();
                return;
            }
        }
    }

    /// Connects, does jobs, and connects again. The waits between tries are
    /// the worker's own, and only what the server takes from it sets them
    /// back. So a connection the account does not allow is tried ever more
    /// rarely, and so is a server that takes a login and nothing more.
    async fn work(&self, conn: &mut Option<Conn>) {
        let mut backoff = Backoff::new(&self.server.timing);
        loop {
            let error = match Conn::connect(&self.server, self.tls.clone()).await {
                Ok(new) => {
                    self.count(1);
                    let error = self.serve(conn.insert(new), &mut backoff).await;
                    *conn = None;
                    self.count(-1);
                    error
                }
                Err(error) => error,
            };
            let wait = backoff.next();
            self.failed(&error, wait);
            sleep(wait).await;
        }
    }

    /// One connection more or less.
    fn count(&self, change: i16) {
        let mut connected = lock(&self.connected);
        *connected = connected.saturating_add_signed(change);
        (self.events)(PoolEvent::Connections {
            connected: *connected,
            of: self.size,
        });
    }

    /// Notes a failure, and the wait before the next try.
    fn failed(&self, error: &NntpError, wait: Duration) {
        let reason = error.to_string();
        lock(&self.jobs).last.clone_from(&reason);
        (self.events)(PoolEvent::Waiting {
            seconds: seconds(wait),
            reason,
        });
    }

    /// Does jobs until the connection fails, and says why it did.
    async fn serve(&self, conn: &mut Conn, backoff: &mut Backoff) -> NntpError {
        loop {
            // The connection first: a job that is waiting must not go to one
            // the server closed in the meantime.
            let job = tokio::select! {
                biased;
                error = conn.closed() => return error,
                job = self.next() => job,
            };
            match self.answer(conn, job).await {
                Ok(true) => backoff.reset(),
                Ok(false) => {}
                Err(error) => return error,
            }
        }
    }

    async fn next(&self) -> Job {
        loop {
            // In line before the look at the queue: no job comes unnoticed in
            // between. `serve` may drop this while it waits, when the
            // connection closes. If it was woken for a job by then, tokio
            // wakes the next in line instead, so that job is not left behind.
            let mut arrived = pin!(self.arrived.notified());
            arrived.as_mut().enable();
            if let Some(job) = lock(&self.jobs).queue.pop_front() {
                return job;
            }
            arrived.await;
        }
    }

    /// Does one job. Whether the server took it: a refusal is `false`, and an
    /// error breaks the connection.
    async fn answer(&self, conn: &mut Conn, job: Job) -> Result<bool, NntpError> {
        match job {
            Job::Post(article, answer) => self.post(conn, article, answer).await,
            Job::Stat(message_id, answer) => self.stat(conn, message_id, answer).await,
        }
    }

    /// Posts an article, once: when the connection breaks after `POST` was
    /// sent, only the caller can find out what became of it.
    async fn post(
        &self,
        conn: &mut Conn,
        article: Article,
        answer: oneshot::Sender<Posted>,
    ) -> Result<bool, NntpError> {
        if let Err(error) = conn.start_post().await {
            self.put(Job::Post(article, answer));
            return Err(error);
        }
        let (posted, refusal, result) = match conn.finish_post(&article).await {
            Ok(reply) => {
                let is_taken = reply.code == 240;
                let refusal = (!is_taken).then(|| reply.line.clone());
                (Posted::Reply(reply), refusal, Ok(is_taken))
            }
            Err(error) => (Posted::Lost, Some(error.to_string()), Err(error)),
        };
        self.settle(refusal);
        // A caller that has gone is no error.
        let _ = answer.send(posted);
        result
    }

    /// Asks for an article, on another connection when this one breaks.
    async fn stat(
        &self,
        conn: &mut Conn,
        message_id: String,
        answer: oneshot::Sender<bool>,
    ) -> Result<bool, NntpError> {
        match conn.stat(&message_id).await {
            Ok(is_there) => {
                self.settle(None);
                let _ = answer.send(is_there);
                Ok(true)
            }
            Err(error) => {
                self.put(Job::Stat(message_id, answer));
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;
    use tokio::io::{AsyncWriteExt, duplex, join};
    use tokio::sync::oneshot::error::TryRecvError;

    use super::*;

    const STALL: Duration = Duration::from_millis(100);
    const MS: Duration = Duration::from_millis(1);

    /// What a pool's workers share, without the workers.
    fn shared() -> Shared {
        let server = Server {
            host: "news.example.invalid".to_owned(),
            port: 563,
            username: String::new(),
            password: String::new(),
            proxy: None,
            timing: Timing {
                stall: STALL,
                ..Timing::default()
            },
        };
        Shared::new(server, crate::nntp::tls(), 1, Arc::new(drop))
    }

    /// An article to post, and where its answer comes.
    fn post() -> (Job, oneshot::Receiver<Posted>) {
        let article = Article {
            from: "a".to_owned(),
            groups: vec!["b".to_owned()],
            subject: "c".to_owned(),
            message_id: "1@a.net".to_owned(),
            body: Vec::new(),
        };
        let (answer, answered) = oneshot::channel();
        (Job::Post(article, answer), answered)
    }

    /// The connection breaks before `POST` is sent: the article is not lost,
    /// another connection gets it.
    #[tokio::test]
    async fn stays_in_the_queue() {
        let shared = shared();
        let (job, mut answered) = post();
        shared.open();
        shared.put(job);
        // It has nothing to read, and nobody takes what is written.
        let (quiet, _other_side) = duplex(64);
        let (broken, _) = duplex(64);
        let mut conn = Conn::over(join(quiet, broken), Duration::from_secs(5));
        let mut backoff = Backoff::new(&Timing::default());
        let error = shared.serve(&mut conn, &mut backoff).await;
        assert!(matches!(error, NntpError::Io(_)), "{error}");
        let jobs = lock(&shared.jobs);
        assert_eq!((jobs.queue.len(), jobs.open), (1, 1));
        assert_eq!(answered.try_recv(), Err(TryRecvError::Empty));
    }

    /// A job that would go back into the queue after a halt is answered, as
    /// the one still in the queue is.
    #[tokio::test]
    async fn halts() {
        let shared = shared();
        let (job, mut with_worker) = post();
        shared.open();
        shared.put(job);
        // Nothing to read, and no room for a whole `POST`.
        let (quiet, _other_side) = duplex(64);
        let (stuck, reader) = duplex(1);
        let mut conn = Conn::over(join(quiet, stuck), Duration::from_secs(5));
        let mut backoff = Backoff::new(&Timing::default());
        let mut serve = pin!(shared.serve(&mut conn, &mut backoff));
        assert!(serve.as_mut().now_or_never().is_none());
        let (job, mut in_queue) = post();
        shared.open();
        shared.put(job);

        lock(&shared.jobs).close();
        assert_eq!(in_queue.try_recv(), Err(TryRecvError::Closed));
        assert_eq!(with_worker.try_recv(), Err(TryRecvError::Empty));
        drop(reader);
        let error = serve.await;
        assert!(matches!(error, NntpError::Io(_)), "{error}");
        assert_eq!(with_worker.try_recv(), Err(TryRecvError::Closed));
        // Nothing is open, so the stall clock stands still.
        let jobs = lock(&shared.jobs);
        assert_eq!((jobs.queue.len(), jobs.open), (0, 0));
    }

    /// Once `POST` is sent the article is answered, whatever happens.
    #[tokio::test]
    async fn is_answered() {
        let shared = shared();
        let (ours, mut theirs) = duplex(1024);
        let mut conn = Conn::over(ours, Duration::from_secs(5));
        let sent = b"340 Send\r\n240 Got it\r\n440 No\r\n430 No\r\n340 Send\r\n";
        theirs.write_all(sent).await.expect("room for it");
        theirs.shutdown().await.expect("the end of the answers");
        let (job, mut answered) = post();
        shared.open();
        let is_taken = shared.answer(&mut conn, job).await;
        assert!(is_taken.expect("an answer"));
        let reply = Reply {
            code: 240,
            line: "240 Got it".to_owned(),
        };
        assert_eq!(answered.try_recv(), Ok(Posted::Reply(reply)));
        // A refusal is an answer, and nothing taken. That an article is not
        // there is what `STAT` asked for.
        let (job, _refused) = post();
        shared.open();
        let is_taken = shared.answer(&mut conn, job).await;
        assert!(!is_taken.expect("an answer"));
        let (answer, mut is_there) = oneshot::channel();
        shared.open();
        let job = Job::Stat("1@a.net".to_owned(), answer);
        let is_taken = shared.answer(&mut conn, job).await;
        assert!(is_taken.expect("an answer"));
        assert_eq!(is_there.try_recv(), Ok(false));
        let (job, mut answered) = post();
        shared.open();
        assert!(shared.answer(&mut conn, job).await.is_err());
        assert_eq!(answered.try_recv(), Ok(Posted::Lost));
        let jobs = lock(&shared.jobs);
        assert_eq!((jobs.queue.len(), jobs.open), (0, 0));
        assert_eq!(jobs.last, "the server closed the connection");
    }

    /// Whatever the server takes starts the stall clock again, a refusal does
    /// not, and it stands still with nothing to do.
    #[tokio::test(start_paused = true)]
    async fn stall_clock() {
        let shared = shared();
        let use_it = async {
            sleep(5 * STALL).await;
            for _ in 0..4 {
                shared.open();
            }
            sleep(STALL - MS).await;
            shared.settle(None);
            sleep(STALL - MS).await;
            shared.settle(None);
            sleep(STALL / 2).await;
            shared.settle(Some("441 No".to_owned()));
        };
        let started = Instant::now();
        tokio::join!(shared.stall(), use_it);
        assert_eq!(started.elapsed(), 5 * STALL + 2 * (STALL - MS) + STALL);
        let jobs = lock(&shared.jobs);
        assert!(jobs.is_closed);
        assert_eq!((jobs.open, jobs.last.as_str()), (1, "441 No"));
    }

    /// A worker that is woken for a job and goes away before it looks passes
    /// the wake-up on.
    #[tokio::test]
    async fn no_job_is_left_behind() {
        let shared = shared();
        let mut first = Box::pin(shared.next());
        let mut second = pin!(shared.next());
        assert!(first.as_mut().now_or_never().is_none());
        assert!(second.as_mut().now_or_never().is_none());
        let (job, _answered) = post();
        shared.put(job);
        // The first was woken, and the second knows of nothing.
        assert!(second.as_mut().now_or_never().is_none());
        drop(first);
        assert!(second.as_mut().now_or_never().is_some());
    }
}
