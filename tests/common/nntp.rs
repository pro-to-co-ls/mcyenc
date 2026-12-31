//! A fake news server.
//!
//! It speaks the part of NNTP the program uses, always with TLS, and keeps
//! the articles it takes. Clones of a `FakeServer` share one state: a test
//! keeps one to look at the articles and to turn the switches while the
//! server runs.
//!
//! ```ignore
//! let fake = FakeServer::new();
//! let addr = FakeNntp::start(fake.clone()).await;
//! let pool = Pool::start(fake.server(addr, timing), fake.tls(), 4, events);
//! fake.drop_at(Point::Stored, 1);
//! assert_eq!(pool.post(article).await, Ok(Posted::Lost));
//! assert_eq!(fake.articles().len(), 1);
//! ```
//!
//! To connect to it
//! - `server(addr, timing)`: the `mcyenc::nntp::Server` for it, with the
//!   account `USER` and `PASSWORD`
//! - `tls()`: the client config that trusts its certificate, and no other
//! - `set_account(user, password)`: adds an account or changes its password
//!
//! What it has
//! - `articles()`, `article(id)`: the articles, in the order they came
//! - `add(article)`, `remove(id)`: puts one there, takes one away. A removed
//!   ID stays known
//! - `posted()`: the ID of every article that arrived whole, also of those it
//!   refused or lost
//! - `count("STAT")`: how many of a command came
//! - `accepted()`, `logins()`: TCP connections and logins since the start
//!
//! How it answers (`times` counts down, `ALWAYS` never ends, 0 switches off)
//! - `refuse_logins(times)`: `LOGIN_REFUSED`
//! - `allow(Some((2, Refusal::Login)))`: so many connections at a time
//! - `answer(command, times, line)`: this line and nothing else, so
//!   `answer("POST", 1, "440 No")` refuses before the article is sent
//! - `refuse_articles(times, line)`: this line after the article
//! - `lose_articles(times)`: 240, and the article is not there
//! - an ID it took before is always refused with `DUPLICATE`
//!
//! How it fails
//! - `drop_at(point, times)`: closes the connection there
//! - `hang_at(point, times)`: says nothing more there
//! - `slow_at(point, times, wait)`: goes on there after `wait`, so
//!   `slow_at(Point::Stored, 1, wait)` has the article and answers 240 late
//! - of the three above a point has one: a later call replaces the earlier
//! - `kick(words)`: closes every open connection now, new ones are welcome
//! - `set_down(true)`: closes every connection, now and until
//!   `set_down(false)`
//!
//! An ID is written without its angle brackets everywhere.

use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use mcyenc::nntp::{Server, Timing};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, split,
};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;

/// The account every fake server has.
pub const USER: &str = "user";
pub const PASSWORD: &str = "secret";

/// A name in its certificate, beside 127.0.0.1 and localhost. It resolves
/// nowhere, so only a proxy gets a connection to it.
pub const NAME: &str = "news.example.invalid";

/// For `times`: never ends.
pub const ALWAYS: usize = usize::MAX;

pub const LOGIN_REFUSED: &str = "481 Authentication failed";
pub const DUPLICATE: &str = "441 Article already seen";

/// Where a server past its connection limit says so.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Refusal {
    /// `502 Too many connections` in place of the greeting.
    Greeting,
    /// `481 Too many connections` to `AUTHINFO PASS`.
    Login,
}

/// A point of a connection where it can fail.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Point {
    /// Connected, before the greeting.
    Greeting,
    /// `POST` came, before its answer.
    Post,
    /// In the middle of an article: its headers came.
    Article,
    /// An article is taken, before its 240.
    Stored,
    /// `STAT` came, before its answer.
    Stat,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Stored {
    pub id: String,
    /// Name and value, in the order they came.
    pub headers: Vec<(String, String)>,
    /// Without dot-stuffing.
    pub body: Vec<u8>,
}

impl Stored {
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut headers = self.headers.iter();
        headers
            .find(|(one, _)| one.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

pub struct FakeNntp;

impl FakeNntp {
    /// Listens on 127.0.0.1 and serves every connection until the test's
    /// runtime ends.
    pub async fn start(server: FakeServer) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 127.0.0.1");
        let addr = listener.local_addr().expect("the listener's address");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let server = server.clone();
                let mut kicked = server.kicks.subscribe();
                let acceptor = {
                    let mut state = server.state();
                    state.accepted += 1;
                    if state.is_down {
                        continue;
                    }
                    state.acceptor.clone()
                };
                tokio::spawn(async move {
                    tokio::select! {
                        Ok(tls) = acceptor.accept(tcp) => session(server, tls, kicked).await,
                        _ = kicked.changed() => {}
                    }
                });
            }
        });
        addr
    }
}

#[derive(Clone)]
pub struct FakeServer {
    state: Arc<Mutex<State>>,
    /// The last words to every connection open now.
    kicks: Arc<watch::Sender<String>>,
}

struct State {
    acceptor: TlsAcceptor,
    client: Arc<ClientConfig>,
    accounts: HashMap<String, String>,
    articles: Vec<Stored>,
    /// Every ID it took, the ones removed or lost included.
    known: HashSet<String>,
    posted: Vec<String>,
    commands: HashMap<String, usize>,
    accepted: usize,
    logins: usize,
    /// Connections that count against the limit.
    admitted: usize,
    limit: Option<(usize, Refusal)>,
    refused_logins: usize,
    /// By command.
    answers: HashMap<String, (usize, String)>,
    refused_articles: (usize, String),
    lost_articles: usize,
    faults: Vec<(Point, Fault, usize)>,
    is_down: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    Drop,
    Hang,
    Slow(Duration),
}

/// Whether this one is still among the `times` to come.
fn use_up(times: &mut usize) -> bool {
    let is_due = *times > 0;
    *times = times.saturating_sub(1);
    is_due
}

impl FakeServer {
    pub fn new() -> FakeServer {
        let (acceptor, client) = certificates();
        FakeServer {
            state: Arc::new(Mutex::new(State {
                acceptor,
                client,
                accounts: HashMap::from([(USER.to_owned(), PASSWORD.to_owned())]),
                articles: Vec::new(),
                known: HashSet::new(),
                posted: Vec::new(),
                commands: HashMap::new(),
                accepted: 0,
                logins: 0,
                admitted: 0,
                limit: None,
                refused_logins: 0,
                answers: HashMap::new(),
                refused_articles: (0, String::new()),
                lost_articles: 0,
                faults: Vec::new(),
                is_down: false,
            })),
            kicks: Arc::new(watch::Sender::new(String::new())),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("the fake server's state")
    }

    /// The client's settings for this server listening at `addr`.
    pub fn server(&self, addr: SocketAddr, timing: Timing) -> Server {
        Server {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: USER.to_owned(),
            password: PASSWORD.to_owned(),
            proxy: None,
            timing,
        }
    }

    /// A client config that trusts this server's root, and nothing else.
    pub fn tls(&self) -> Arc<ClientConfig> {
        self.state().client.clone()
    }

    /// Adds an account, or changes its password.
    pub fn set_account(&self, user: &str, password: &str) {
        let mut state = self.state();
        state.accounts.insert(user.to_owned(), password.to_owned());
    }

    pub fn articles(&self) -> Vec<Stored> {
        self.state().articles.clone()
    }

    pub fn article(&self, id: &str) -> Option<Stored> {
        self.state().find(id).cloned()
    }

    /// Puts an article there as if it had been posted before.
    pub fn add(&self, article: Stored) {
        let mut state = self.state();
        state.known.insert(article.id.clone());
        state.articles.push(article);
    }

    /// Whether there was one.
    pub fn remove(&self, id: &str) -> bool {
        let mut state = self.state();
        let before = state.articles.len();
        state.articles.retain(|one| one.id != id);
        state.articles.len() < before
    }

    /// The ID of every article that arrived whole, in order.
    pub fn posted(&self) -> Vec<String> {
        self.state().posted.clone()
    }

    /// How many commands with this first word came, on all connections.
    pub fn count(&self, command: &str) -> usize {
        let state = self.state();
        state.commands.get(command).copied().unwrap_or(0)
    }

    pub fn accepted(&self) -> usize {
        self.state().accepted
    }

    pub fn logins(&self) -> usize {
        self.state().logins
    }

    pub fn refuse_logins(&self, times: usize) {
        self.state().refused_logins = times;
    }

    /// At most so many connections at a time; `None` is no limit.
    pub fn allow(&self, limit: Option<(usize, Refusal)>) {
        self.state().limit = limit;
    }

    /// The next `times` commands with this first word get this line as their
    /// whole answer.
    pub fn answer(&self, command: &str, times: usize, line: &str) {
        let mut state = self.state();
        let answer = (times, line.to_owned());
        state.answers.insert(command.to_owned(), answer);
    }

    /// The next `times` articles are read to their end and refused.
    pub fn refuse_articles(&self, times: usize, line: &str) {
        self.state().refused_articles = (times, line.to_owned());
    }

    /// The next `times` articles are taken with 240 and not kept.
    pub fn lose_articles(&self, times: usize) {
        self.state().lost_articles = times;
    }

    pub fn drop_at(&self, point: Point, times: usize) {
        self.fail_at(point, Fault::Drop, times);
    }

    pub fn hang_at(&self, point: Point, times: usize) {
        self.fail_at(point, Fault::Hang, times);
    }

    pub fn slow_at(&self, point: Point, times: usize, wait: Duration) {
        self.fail_at(point, Fault::Slow(wait), times);
    }

    fn fail_at(&self, point: Point, fault: Fault, times: usize) {
        let mut state = self.state();
        state.faults.retain(|(one, ..)| *one != point);
        state.faults.push((point, fault, times));
    }

    /// Closes every connection open now, with these last words if any.
    pub fn kick(&self, words: &str) {
        self.kicks.send_replace(words.to_owned());
    }

    pub fn set_down(&self, is_down: bool) {
        self.state().is_down = is_down;
        if is_down {
            self.kick("");
        }
    }

    /// Goes wrong or slow here if a test asked for it: an error closes the
    /// connection.
    async fn reach(&self, point: Point) -> io::Result<()> {
        let fault = {
            let mut state = self.state();
            let mut faults = state.faults.iter_mut();
            faults
                .find(|(one, ..)| *one == point)
                .and_then(|(_, fault, times)| use_up(times).then_some(*fault))
        };
        match fault {
            None => Ok(()),
            Some(Fault::Drop) => Err(ErrorKind::ConnectionAborted.into()),
            Some(Fault::Hang) => std::future::pending().await,
            Some(Fault::Slow(wait)) => {
                tokio::time::sleep(wait).await;
                Ok(())
            }
        }
    }
}

impl State {
    fn find(&self, id: &str) -> Option<&Stored> {
        self.articles.iter().find(|one| one.id == id)
    }

    /// The answer to an article that arrived whole.
    fn take(&mut self, article: Stored) -> String {
        self.posted.push(article.id.clone());
        if use_up(&mut self.refused_articles.0) {
            return self.refused_articles.1.clone();
        }
        if !self.known.insert(article.id.clone()) {
            return DUPLICATE.to_owned();
        }
        let line = format!("240 Article received <{}>", article.id);
        if !use_up(&mut self.lost_articles) {
            self.articles.push(article);
        }
        line
    }
}

/// The server's side of TLS, and a client config that trusts it.
fn certificates() -> (TlsAcceptor, Arc<ClientConfig>) {
    let mut root = CertificateParams::new(Vec::<String>::new()).expect("root parameters");
    root.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    root.distinguished_name
        .push(DnType::CommonName, "fake news root");
    let root = CertifiedIssuer::self_signed(root, KeyPair::generate().expect("a root key"))
        .expect("the root");
    let key = KeyPair::generate().expect("a server key");
    let names = ["127.0.0.1", "localhost", NAME].map(str::to_owned);
    let cert = CertificateParams::new(names)
        .expect("server parameters")
        .signed_by(&key, &*root)
        .expect("the server certificate");
    let server = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .expect("the server config");
    let mut roots = RootCertStore::empty();
    roots.add(root.der().clone()).expect("the fake's root");
    let client = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    (TlsAcceptor::from(Arc::new(server)), Arc::new(client))
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// A place among the connections the limit allows, for as long as it lives.
struct Place(FakeServer);

impl Place {
    fn take(fake: &FakeServer) -> Result<Place, Refusal> {
        let mut state = fake.state();
        match state.limit {
            Some((limit, refusal)) if state.admitted >= limit => Err(refusal),
            _ => {
                state.admitted += 1;
                Ok(Place(fake.clone()))
            }
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.state().admitted -= 1;
    }
}

/// Serves one connection. It ends with a TLS goodbye after `QUIT` and a kick,
/// and without one where a test asked for a drop.
async fn session<S>(fake: FakeServer, stream: S, mut kicked: watch::Receiver<String>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read, mut write) = split(stream);
    let mut read = BufReader::new(read);
    let ended = tokio::select! {
        ended = converse(&fake, &mut read, &mut write) => ended,
        Ok(()) = kicked.changed() => {
            let words = kicked.borrow().clone();
            if words.is_empty() { Ok(()) } else { say(&mut write, &words).await }
        }
    };
    if ended.is_ok() {
        let _ = write.shutdown().await;
    }
}

async fn say<W: AsyncWrite + Unpin>(write: &mut W, line: &str) -> io::Result<()> {
    write.write_all(format!("{line}\r\n").as_bytes()).await?;
    write.flush().await
}

/// A line without its CRLF.
async fn read_line<R: AsyncBufRead + Unpin>(read: &mut R) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    read.read_until(b'\n', &mut line).await?;
    match line.strip_suffix(b"\r\n") {
        Some(line) => Ok(line.to_vec()),
        None => Err(ErrorKind::UnexpectedEof.into()),
    }
}

async fn converse<R, W>(fake: &FakeServer, read: &mut R, write: &mut W) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    fake.reach(Point::Greeting).await?;
    let place = Place::take(fake);
    if let Err(Refusal::Greeting) = place {
        return say(write, "502 Too many connections").await;
    }
    say(write, "200 fake news server ready").await?;
    let mut user = String::new();
    let mut is_in = false;
    loop {
        let line = read_line(read).await?;
        let line = String::from_utf8_lossy(&line).into_owned();
        let (command, rest) = line.split_once(' ').unwrap_or((&line, ""));
        let answer = {
            let mut state = fake.state();
            *state.commands.entry(command.to_owned()).or_default() += 1;
            let answer = state.answers.get_mut(command);
            answer.and_then(|(times, line)| use_up(times).then(|| line.clone()))
        };
        if let Some(answer) = answer {
            say(write, &answer).await?;
            continue;
        }
        let id = rest.trim_start_matches('<').trim_end_matches('>');
        match (command, rest.split_once(' ')) {
            ("QUIT", _) => return say(write, "205 Bye").await,
            ("AUTHINFO", Some(("USER", name))) => {
                name.clone_into(&mut user);
                say(write, "381 Password required").await?;
            }
            ("AUTHINFO", Some(("PASS", password))) => {
                let line = {
                    let mut state = fake.state();
                    let is_known = state.accounts.get(&user).is_some_and(|one| one == password);
                    if place.is_err() {
                        "481 Too many connections"
                    } else if use_up(&mut state.refused_logins) || !is_known {
                        LOGIN_REFUSED
                    } else {
                        state.logins += 1;
                        is_in = true;
                        "281 Ok"
                    }
                };
                say(write, line).await?;
            }
            _ if !is_in => say(write, "480 Authentication required").await?,
            ("POST", _) => {
                fake.reach(Point::Post).await?;
                say(write, "340 Send article").await?;
                let article = read_article(fake, read).await?;
                let line = fake.state().take(article);
                if line.starts_with("240") {
                    fake.reach(Point::Stored).await?;
                }
                say(write, &line).await?;
            }
            ("STAT", _) => {
                fake.reach(Point::Stat).await?;
                let line = match fake.article(id) {
                    Some(_) => format!("223 0 <{id}>"),
                    None => "430 No such article".to_owned(),
                };
                say(write, &line).await?;
            }
            ("BODY", _) => match fake.article(id) {
                Some(article) => {
                    say(write, &format!("222 0 <{id}>")).await?;
                    write.write_all(&dot_stuff(&article.body)).await?;
                    say(write, ".").await?;
                }
                None => say(write, "430 No such article").await?,
            },
            _ => say(write, "500 What?").await?,
        }
    }
}

/// Reads an article up to its final dot.
async fn read_article<R: AsyncBufRead + Unpin>(
    fake: &FakeServer,
    read: &mut R,
) -> io::Result<Stored> {
    let mut headers = Vec::new();
    loop {
        let line = read_line(read).await?;
        if line.is_empty() {
            break;
        }
        let line = String::from_utf8_lossy(&line).into_owned();
        let (name, value) = line.split_once(": ").unwrap_or((&line, ""));
        headers.push((name.to_owned(), value.to_owned()));
    }
    fake.reach(Point::Article).await?;
    let mut body = Vec::new();
    loop {
        let line = read_line(read).await?;
        if line == b"." {
            break;
        }
        body.extend_from_slice(line.strip_prefix(b".").unwrap_or(&line));
        body.extend_from_slice(b"\r\n");
    }
    let mut article = Stored {
        id: String::new(),
        headers,
        body,
    };
    let id = article.header("Message-ID").unwrap_or_default();
    article.id = id.trim_matches(['<', '>']).to_owned();
    Ok(article)
}

fn dot_stuff(body: &[u8]) -> Vec<u8> {
    let mut text = Vec::with_capacity(body.len());
    for line in body.split_inclusive(|&byte| byte == b'\n') {
        if line.starts_with(b".") {
            text.push(b'.');
        }
        text.extend_from_slice(line);
    }
    text
}
