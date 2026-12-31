//! The connection and the pool against a fake news server and a fake proxy.

mod common;

use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::nntp::{
    ALWAYS, DUPLICATE, FakeNntp, FakeServer, LOGIN_REFUSED, NAME, PASSWORD, Point, Refusal, Stored,
    USER,
};
use common::socks::{Asked, FakeSocks, Target};
use futures_util::FutureExt;
use futures_util::future::join_all;
use mcyenc::nntp::{
    Article, Conn, NntpError, Pool, PoolEvent, Posted, Proxy, Reply, Server, Stalled, Timing,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

/// Limits no passing test comes near, and waits of milliseconds.
fn timing() -> Timing {
    Timing {
        connect: Duration::from_secs(5),
        answer: Duration::from_secs(5),
        retry_first: Duration::from_millis(10),
        retry_max: Duration::from_millis(20),
        stall: Duration::from_secs(10),
        check_wait: Duration::from_millis(10),
        recheck: Duration::from_millis(5),
        sync: Duration::from_millis(10),
    }
}

/// A fake server that is up, and the settings for it.
async fn start() -> (FakeServer, Server) {
    let fake = FakeServer::new();
    let addr = FakeNntp::start(fake.clone()).await;
    let server = fake.server(addr, timing());
    (fake, server)
}

async fn connect(fake: &FakeServer, server: &Server) -> Conn {
    let conn = Conn::connect(server, fake.tls()).await;
    conn.map_err(|error| error.to_string()).expect("a login")
}

/// Why there is no connection.
async fn refusal(fake: &FakeServer, server: &Server) -> NntpError {
    let conn = Conn::connect(server, fake.tls()).await;
    conn.err().expect("no login")
}

fn article(id: &str, body: &[u8]) -> Article {
    Article {
        from: "Poster <poster@example.invalid>".to_owned(),
        groups: vec!["alt.binaries.test".to_owned(), "alt.test".to_owned()],
        subject: format!("subject of {id}"),
        message_id: id.to_owned(),
        body: body.to_vec(),
    }
}

/// Waits until it is so.
async fn until(is_so: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !is_so() {
        assert!(Instant::now() < end, "it never came to that");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test]
async fn logs_in() {
    let (fake, server) = start().await;
    let conn = connect(&fake, &server).await;
    assert_eq!((fake.logins(), fake.count("QUIT")), (1, 0));
    conn.quit().await;
    until(|| fake.count("QUIT") == 1).await;
}

#[tokio::test]
async fn refused_login() {
    let (fake, mut server) = start().await;
    server.password = "wrong".to_owned();
    let error = refusal(&fake, &server).await;
    assert!(matches!(&error, NntpError::Refused(line) if line == LOGIN_REFUSED));
    assert_eq!(error.to_string(), LOGIN_REFUSED);
}

#[tokio::test]
async fn refused_user() {
    let (fake, server) = start().await;
    fake.answer("AUTHINFO", 1, "482 Not now");
    let error = refusal(&fake, &server).await;
    assert!(matches!(error, NntpError::Refused(line) if line == "482 Not now"));
    assert_eq!(fake.count("AUTHINFO"), 1);
}

#[tokio::test]
async fn refused_greeting() {
    let (fake, server) = start().await;
    fake.allow(Some((0, Refusal::Greeting)));
    let error = refusal(&fake, &server).await;
    assert!(matches!(error, NntpError::Refused(line) if line == "502 Too many connections"));
}

#[tokio::test]
async fn too_many_logins() {
    let (fake, server) = start().await;
    fake.allow(Some((1, Refusal::Login)));
    let _first = connect(&fake, &server).await;
    let error = refusal(&fake, &server).await;
    assert!(matches!(error, NntpError::Refused(line) if line == "481 Too many connections"));
}

#[tokio::test]
async fn another_ca() {
    let (fake, server) = start().await;
    let conn = Conn::connect(&server, mcyenc::nntp::tls()).await;
    let error = conn.err().expect("a certificate nobody knows");
    assert!(matches!(&error, NntpError::Io(_)), "{error}");
    assert!(error.to_string().contains("certificate"), "{error}");
    assert_eq!(fake.logins(), 0);
}

#[tokio::test]
async fn not_a_host_name() {
    let (fake, mut server) = start().await;
    server.host = "news example".to_owned();
    let error = refusal(&fake, &server).await;
    assert_eq!(error.to_string(), "not a host name: news example");
}

#[tokio::test]
async fn posts() {
    let (fake, server) = start().await;
    let mut conn = connect(&fake, &server).await;
    let reply = conn.post(&article("1@a.net", b"line\r\n")).await;
    assert_eq!(reply.expect("an answer").code, 240);
    let headers = [
        ("From", "Poster <poster@example.invalid>"),
        ("Newsgroups", "alt.binaries.test,alt.test"),
        ("Subject", "subject of 1@a.net"),
        ("Message-ID", "<1@a.net>"),
    ];
    let stored = Stored {
        id: "1@a.net".to_owned(),
        headers: headers.map(|(n, v)| (n.to_owned(), v.to_owned())).to_vec(),
        body: b"line\r\n".to_vec(),
    };
    assert_eq!(fake.articles(), [stored]);
}

#[tokio::test]
async fn dot_stuffing() {
    let (fake, server) = start().await;
    let mut conn = connect(&fake, &server).await;
    let body = b".\r\n..\r\n.a\r\nb.\r\n.\r\n";
    let reply = conn.post(&article("1@a.net", body)).await;
    assert_eq!(reply.expect("an answer").code, 240);
    assert_eq!(fake.articles()[0].body, body);
    let read = conn.body("1@a.net").await.expect("an answer");
    assert_eq!(read.as_deref(), Some(body.as_slice()));
}

/// More than any buffer on the way holds, and no line end at its end.
#[tokio::test]
async fn posts_a_large_article() {
    let (fake, server) = start().await;
    let mut conn = connect(&fake, &server).await;
    let body = vec![b'x'; 3 << 20];
    let reply = conn.post(&article("1@a.net", &body)).await;
    assert_eq!(reply.expect("an answer").code, 240);
    let stored = &fake.articles()[0].body;
    assert_eq!(stored.strip_suffix(b"\r\n"), Some(body.as_slice()));
}

#[tokio::test]
async fn posts_an_empty_article() {
    let (fake, server) = start().await;
    let mut conn = connect(&fake, &server).await;
    let reply = conn.post(&article("1@a.net", b"")).await;
    assert_eq!(reply.expect("an answer").code, 240);
    assert_eq!(fake.articles()[0].body, b"");
    let read = conn.body("1@a.net").await.expect("an answer");
    assert_eq!(read, Some(Vec::new()));
}

/// An answer that takes its time is still one.
#[tokio::test]
async fn slow_answer() {
    let (fake, server) = start().await;
    let mut conn = connect(&fake, &server).await;
    let wait = Duration::from_millis(50);
    fake.slow_at(Point::Stored, 1, wait);
    let started = Instant::now();
    let reply = conn.post(&article("1@a.net", b"")).await;
    assert_eq!(reply.expect("an answer").code, 240);
    assert!(started.elapsed() >= wait);
    assert_eq!(fake.articles().len(), 1);
}

#[tokio::test]
async fn refused_article() {
    let (fake, server) = start().await;
    let mut conn = connect(&fake, &server).await;
    fake.refuse_articles(1, "441 No");
    let reply = |code, line: &str| Reply {
        code,
        line: line.to_owned(),
    };
    let refused = conn.post(&article("1@a.net", b"")).await;
    assert_eq!(refused.expect("an answer"), reply(441, "441 No"));
    let taken = conn.post(&article("1@a.net", b"")).await;
    assert_eq!(taken.expect("an answer").code, 240);
    let twice = conn.post(&article("1@a.net", b"")).await;
    assert_eq!(twice.expect("an answer"), reply(441, DUPLICATE));
    assert_eq!(fake.posted(), ["1@a.net"; 3]);
}

#[tokio::test]
async fn refused_post() {
    let (fake, server) = start().await;
    let mut conn = connect(&fake, &server).await;
    fake.answer("POST", 1, "440 Posting not permitted");
    let refused = conn.post(&article("1@a.net", b"")).await;
    let refused = refused.expect("an answer");
    assert_eq!(refused.code, 440);
    assert_eq!(refused.line, "440 Posting not permitted");
    assert!(fake.posted().is_empty());
    let taken = conn.post(&article("1@a.net", b"")).await;
    assert_eq!(taken.expect("an answer").code, 240);
}

#[tokio::test]
async fn stats() {
    let (fake, server) = start().await;
    let mut conn = connect(&fake, &server).await;
    conn.post(&article("1@a.net", b"")).await.expect("a post");
    assert!(conn.stat("1@a.net").await.expect("an answer"));
    assert!(fake.remove("1@a.net"));
    assert!(!conn.stat("1@a.net").await.expect("an answer"));
    fake.answer("STAT", 1, "500 What?");
    let error = conn.stat("1@a.net").await.expect_err("not an answer");
    assert!(matches!(error, NntpError::Protocol(line) if line == "500 What?"));
}

#[tokio::test]
async fn body() {
    let (fake, server) = start().await;
    let mut conn = connect(&fake, &server).await;
    for (id, body) in [("1@a.net", "a\r\n"), ("2@a.net", "")] {
        let body = body.as_bytes().to_vec();
        fake.add(Stored {
            id: id.to_owned(),
            headers: Vec::new(),
            body: body.clone(),
        });
        assert_eq!(conn.body(id).await.expect("an answer"), Some(body));
    }
    assert_eq!(conn.body("3@a.net").await.expect("an answer"), None);
    fake.answer("BODY", 1, "500 What?");
    let error = conn.body("1@a.net").await.expect_err("not an answer");
    assert!(matches!(error, NntpError::Protocol(line) if line == "500 What?"));
}

#[tokio::test]
async fn timeout() {
    let (fake, mut server) = start().await;
    server.timing.answer = Duration::from_millis(50);
    let mut conn = connect(&fake, &server).await;
    fake.hang_at(Point::Stat, 1);
    let error = conn.stat("1@a.net").await.expect_err("no answer");
    assert!(matches!(error, NntpError::Timeout), "{error}");
    let error = conn.stat("1@a.net").await.expect_err("out of step");
    assert_eq!(error.to_string(), "an earlier command failed");
    let error = conn.post(&article("1@a.net", b"")).await;
    assert!(matches!(error, Err(NntpError::Io(_))));
    assert_eq!((fake.count("STAT"), fake.count("POST")), (1, 0));
    conn.quit().await;
    assert_eq!(fake.count("QUIT"), 0);
}

/// The limit of connecting holds for the whole way through the login, and
/// the one of an answer does not count there.
#[tokio::test]
async fn connect_timeout() {
    let (fake, mut server) = start().await;
    server.timing.connect = Duration::from_millis(100);
    server.timing.answer = Duration::ZERO;
    fake.hang_at(Point::Greeting, 1);
    let started = Instant::now();
    let error = refusal(&fake, &server).await;
    assert!(matches!(error, NntpError::Timeout), "{error}");
    assert!(started.elapsed() >= server.timing.connect);
}

/// What a dropped call left unread is never taken for the next answer.
#[tokio::test]
async fn dropped_call() {
    let (fake, server) = start().await;
    let mut conn = connect(&fake, &server).await;
    fake.hang_at(Point::Stat, 1);
    let limit = Duration::from_millis(20);
    let dropped = tokio::time::timeout(limit, conn.stat("1@a.net")).await;
    assert!(dropped.is_err());
    let error = conn.stat("1@a.net").await.expect_err("out of step");
    assert_eq!(error.to_string(), "an earlier command failed");
}

#[tokio::test]
async fn closed_by_the_server() {
    let (fake, server) = start().await;
    let mut conn = connect(&fake, &server).await;
    fake.drop_at(Point::Stat, 1);
    let error = conn.stat("1@a.net").await.expect_err("no answer");
    assert_eq!(error.to_string(), "the server closed the connection");
}

/// The settings for `server` through a proxy that is up.
async fn through(socks: &FakeSocks, server: Server) -> Server {
    let addr = socks.start().await;
    Server {
        host: NAME.to_owned(),
        port: 563,
        proxy: Some(socks.proxy(addr)),
        ..server
    }
}

#[tokio::test]
async fn through_proxy() {
    let (fake, server) = start().await;
    let socks = FakeSocks::new(([127, 0, 0, 1], server.port).into());
    let server = through(&socks, server).await;
    let mut conn = connect(&fake, &server).await;
    assert!(!conn.stat("1@a.net").await.expect("an answer"));
    let asked = Asked {
        target: Target::Name(NAME.to_owned()),
        port: 563,
        login: None,
    };
    assert_eq!(socks.asked(), [asked]);
}

#[tokio::test]
async fn through_proxy_with_login() {
    let (fake, server) = start().await;
    let socks = FakeSocks::new(([127, 0, 0, 1], server.port).into());
    socks.require("proxy user", "proxy password");
    let mut server = through(&socks, server).await;
    connect(&fake, &server).await;
    let login = ("proxy user".to_owned(), "proxy password".to_owned());
    let asked = Asked {
        target: Target::Name(NAME.to_owned()),
        port: 563,
        login: Some(login),
    };
    assert_eq!(socks.asked(), std::slice::from_ref(&asked));

    if let Some(proxy) = &mut server.proxy {
        proxy.password = "wrong".to_owned();
    }
    let error = refusal(&fake, &server).await;
    assert!(matches!(error, NntpError::Proxy(_)), "{error}");
    assert_eq!((socks.asked().len(), fake.accepted()), (1, 1));
}

#[tokio::test]
async fn proxy_refuses() {
    let (fake, server) = start().await;
    let socks = FakeSocks::new(([127, 0, 0, 1], server.port).into());
    socks.refuse();
    let server = through(&socks, server).await;
    let error = refusal(&fake, &server).await;
    let text = "proxy: Connection not allowed by ruleset";
    assert_eq!(error.to_string(), text);
    assert_eq!((socks.asked().len(), fake.accepted()), (1, 0));
}

fn proxy_at(host: &str, port: u16) -> Option<Proxy> {
    Some(Proxy {
        host: host.to_owned(),
        port,
        username: String::new(),
        password: String::new(),
    })
}

/// The server could be reached directly in this test and the two after it:
/// its address is the host.
#[tokio::test]
async fn proxy_down() {
    let (fake, mut server) = start().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let nobody = listener.local_addr().expect("its address");
    drop(listener);
    let reason = TcpStream::connect(nobody).await.expect_err("nobody");
    server.proxy = proxy_at("127.0.0.1", nobody.port());
    let error = refusal(&fake, &server).await;
    assert!(matches!(error, NntpError::Proxy(_)), "{error}");
    assert_eq!(error.to_string(), format!("proxy: {reason}"));
    assert_eq!(fake.accepted(), 0);
}

/// No name server is asked: a part of a name has 63 letters at most.
#[tokio::test]
async fn proxy_unknown() {
    let (fake, mut server) = start().await;
    let host = "x".repeat(64);
    let reason = TcpStream::connect((host.as_str(), 1080)).await;
    let reason = reason.expect_err("no such name");
    server.proxy = proxy_at(&host, 1080);
    let error = refusal(&fake, &server).await;
    assert!(matches!(error, NntpError::Proxy(_)), "{error}");
    assert_eq!(error.to_string(), format!("proxy: {reason}"));
    assert_eq!(fake.accepted(), 0);
}

/// It takes the connection and says nothing: that is not the server's doing.
#[tokio::test]
async fn proxy_silent() {
    let (fake, mut server) = start().await;
    let silent = TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let port = silent.local_addr().expect("its address").port();
    server.proxy = proxy_at("127.0.0.1", port);
    server.timing.connect = Duration::from_millis(100);
    let error = refusal(&fake, &server).await;
    assert!(matches!(error, NntpError::Proxy(_)), "{error}");
    assert_eq!(error.to_string(), "proxy: no answer");
    assert_eq!(fake.accepted(), 0);
}

/// What a pool reported, in order, and when.
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<(Instant, PoolEvent)>>>);

impl Events {
    fn all(&self) -> Vec<PoolEvent> {
        let events = self.0.lock().expect("the events");
        events.iter().map(|(_, event)| event.clone()).collect()
    }

    /// When each failure was reported.
    fn failures(&self) -> Vec<Instant> {
        let events = self.0.lock().expect("the events");
        let is_failure = |event: &PoolEvent| matches!(event, PoolEvent::Waiting { .. });
        let failures = events.iter().filter(|(_, event)| is_failure(event));
        failures.map(|(at, _)| *at).collect()
    }

    /// How many connections the last `Connections` said, 0 before the first.
    fn connected(&self) -> u16 {
        let connected = |event: &PoolEvent| match event {
            PoolEvent::Connections { connected, .. } => Some(*connected),
            PoolEvent::Waiting { .. } => None,
        };
        self.all().iter().rev().find_map(connected).unwrap_or(0)
    }
}

fn pool(fake: &FakeServer, server: Server, connections: u16) -> (Pool, Events) {
    let events = Events::default();
    let sink = events.clone();
    let push = move |event| {
        let mut events = sink.0.lock().expect("the events");
        events.push((Instant::now(), event));
    };
    let pool = Pool::start(server, fake.tls(), connections, Arc::new(push));
    (pool, events)
}

/// Posts so many articles at once and gives the answers.
async fn post_all(pool: &Pool, name: &str, count: usize) -> Vec<Result<Posted, Stalled>> {
    let post = |n| pool.post(article(&format!("{n}@{name}.net"), b"body\r\n"));
    join_all((0..count).map(post)).await
}

fn is_taken(answer: &Result<Posted, Stalled>) -> bool {
    matches!(answer, Ok(Posted::Reply(reply)) if reply.code == 240)
}

#[tokio::test]
async fn pool_posts() {
    let (fake, server) = start().await;
    let (pool, events) = pool(&fake, server, 4);
    assert_eq!((pool.size(), pool.timing()), (4, timing()));
    assert!(post_all(&pool, "a", 50).await.iter().all(is_taken));
    let mut ids: Vec<String> = fake.articles().into_iter().map(|one| one.id).collect();
    ids.sort();
    let mut posted: Vec<String> = (0..50).map(|n| format!("{n}@a.net")).collect();
    posted.sort();
    assert_eq!(ids, posted);
    until(|| events.connected() == 4).await;
    let all_up = PoolEvent::Connections {
        connected: 4,
        of: 4,
    };
    assert!(events.all().contains(&all_up));
    assert_eq!(pool.stat("7@a.net".to_owned()).await, Ok(true));
    assert_eq!(pool.stat("50@a.net".to_owned()).await, Ok(false));
    pool.close().await;
    until(|| fake.count("QUIT") == 4).await;
    assert_eq!(events.connected(), 0);
}

/// As many articles at a time as there are connections, and no more.
#[tokio::test]
async fn pool_in_flight() {
    let (fake, server) = start().await;
    let (pool, _) = pool(&fake, server, 3);
    fake.hang_at(Point::Stored, ALWAYS);
    let limit = Duration::from_millis(300);
    let posts = tokio::time::timeout(limit, post_all(&pool, "a", 5)).await;
    assert!(posts.is_err(), "nothing was answered");
    assert_eq!(fake.count("POST"), 3);
}

#[tokio::test]
async fn pool_limit() {
    let (fake, server) = start().await;
    fake.allow(Some((2, Refusal::Login)));
    let (pool, events) = pool(&fake, server, 5);
    assert!(post_all(&pool, "a", 30).await.iter().all(is_taken));
    until(|| events.connected() == 2).await;
    // The other three keep trying, and each try says why it failed.
    let seen = events.all().len();
    until(|| events.all().len() > seen + 6).await;
    let refused = PoolEvent::Waiting {
        seconds: 1,
        reason: "481 Too many connections".to_owned(),
    };
    assert_eq!(events.all()[seen..seen + 6], vec![refused; 6]);
    assert_eq!((events.connected(), fake.logins()), (2, 2));
}

/// A connection the account does not allow is tried ever more rarely, however
/// much the others post.
#[tokio::test]
async fn pool_limit_waits_grow() {
    let (fake, mut server) = start().await;
    fake.allow(Some((1, Refusal::Login)));
    server.timing.retry_first = Duration::from_millis(5);
    server.timing.retry_max = Duration::from_millis(40);
    let (pool, events) = pool(&fake, server, 2);
    let post = async {
        let mut posted = 0;
        while events.failures().len() < 7 {
            assert!(
                post_all(&pool, &posted.to_string(), 1)
                    .await
                    .iter()
                    .all(is_taken)
            );
            posted += 1;
        }
    };
    let limit = Duration::from_secs(5);
    let posted = tokio::time::timeout(limit, post).await;
    posted.expect("seven failures");
    let failures = events.failures();
    let waits = failures.windows(2).map(|two| two[1] - two[0]);
    for (wait, least) in waits.zip([5, 10, 20, 40, 40, 40]) {
        assert!(wait >= Duration::from_millis(least), "{failures:?}");
    }
}

/// A server that takes every login and then closes the connection is not
/// logged into again and again at the first wait.
#[tokio::test]
async fn pool_login_is_not_enough() {
    let (fake, mut server) = start().await;
    fake.drop_at(Point::Stat, ALWAYS);
    server.timing.retry_first = Duration::from_millis(5);
    server.timing.retry_max = Duration::from_millis(40);
    let (pool, events) = pool(&fake, server, 1);
    tokio::select! {
        answer = pool.stat("1@a.net".to_owned()) => panic!("{answer:?}"),
        () = until(|| events.failures().len() >= 7) => {}
    }
    assert!(fake.logins() >= 7);
    let failures = events.failures();
    let waits = failures.windows(2).map(|two| two[1] - two[0]);
    for (wait, least) in waits.zip([5, 10, 20, 40, 40, 40]) {
        assert!(wait >= Duration::from_millis(least), "{failures:?}");
    }
}

/// An article the server took sets the waits of its worker back. The first
/// six come to a second, so a seventh would be shown as 2.
#[tokio::test]
async fn pool_waits_start_again() {
    let (fake, mut server) = start().await;
    fake.refuse_logins(6);
    server.timing.retry_first = Duration::from_millis(16);
    server.timing.retry_max = Duration::from_secs(60);
    let (pool, events) = pool(&fake, server, 1);
    assert!(is_taken(&pool.post(article("1@a.net", b"")).await));
    assert_eq!(events.failures().len(), 6);
    fake.kick("400 Idle timeout");
    until(|| events.failures().len() == 7).await;
    let first_again = PoolEvent::Waiting {
        seconds: 1,
        reason: "400 Idle timeout".to_owned(),
    };
    assert!(events.all().contains(&first_again), "{:?}", events.all());
}

#[tokio::test]
async fn pool_reconnects() {
    let (fake, server) = start().await;
    fake.refuse_logins(4);
    let (pool, events) = pool(&fake, server, 4);
    assert!(post_all(&pool, "a", 10).await.iter().all(is_taken));
    let waiting = PoolEvent::Waiting {
        seconds: 1,
        reason: LOGIN_REFUSED.to_owned(),
    };
    assert_eq!(events.all().first(), Some(&waiting));
    until(|| events.connected() == 4).await;
}

#[tokio::test]
async fn pool_lost() {
    let (fake, server) = start().await;
    let (pool, _) = pool(&fake, server, 1);
    fake.drop_at(Point::Article, 1);
    assert_eq!(pool.post(article("1@a.net", b"")).await, Ok(Posted::Lost));
    assert!(fake.articles().is_empty());
    fake.drop_at(Point::Post, 1);
    assert_eq!(pool.post(article("2@a.net", b"")).await, Ok(Posted::Lost));
    assert!(fake.articles().is_empty());
    fake.drop_at(Point::Stored, 1);
    assert_eq!(pool.post(article("3@a.net", b"")).await, Ok(Posted::Lost));
    assert_eq!(pool.stat("3@a.net".to_owned()).await, Ok(true));
    assert_eq!(fake.posted(), ["3@a.net"]);
}

#[tokio::test]
async fn pool_refused() {
    let (fake, server) = start().await;
    let (pool, _) = pool(&fake, server, 1);
    fake.refuse_articles(1, "441 No");
    let reply = Reply {
        code: 441,
        line: "441 No".to_owned(),
    };
    let refused = pool.post(article("1@a.net", b"")).await;
    assert_eq!(refused, Ok(Posted::Reply(reply)));
    assert!(is_taken(&pool.post(article("1@a.net", b"")).await));
    assert_eq!(fake.accepted(), 1);
}

/// A `STAT` changes nothing on the server, so it is asked again.
#[tokio::test]
async fn pool_asks_again() {
    let (fake, server) = start().await;
    let (pool, _) = pool(&fake, server, 1);
    fake.drop_at(Point::Stat, 2);
    fake.answer("STAT", 1, "400 Shutting down");
    assert_eq!(pool.stat("1@a.net".to_owned()).await, Ok(false));
    assert_eq!((fake.count("STAT"), fake.accepted()), (4, 4));
}

/// A server may close a connection nothing was asked on for a while: that
/// costs no article.
#[tokio::test]
async fn pool_idle_close() {
    let (fake, server) = start().await;
    let (pool, events) = pool(&fake, server, 1);
    for (words, reason) in [
        ("400 Idle timeout", "400 Idle timeout"),
        ("", "the server closed the connection"),
    ] {
        until(|| events.connected() == 1).await;
        let before = events.all().len();
        fake.kick(words);
        until(|| events.all().len() == before + 3).await;
        let down = PoolEvent::Connections {
            connected: 0,
            of: 1,
        };
        let waiting = PoolEvent::Waiting {
            seconds: 1,
            reason: reason.to_owned(),
        };
        assert_eq!(events.all()[before..before + 2], [down, waiting]);
        let id = format!("{before}@a.net");
        assert!(is_taken(&pool.post(article(&id, b"")).await));
    }
}

#[tokio::test]
async fn pool_outage() {
    let (fake, server) = start().await;
    let (pool, events) = pool(&fake, server, 3);
    assert!(post_all(&pool, "before", 5).await.iter().all(is_taken));
    fake.set_down(true);
    until(|| events.connected() == 0).await;
    let after = post_all(&pool, "after", 5);
    let up_again = async {
        let tries = fake.accepted();
        until(|| fake.accepted() > tries + 3).await;
        assert_eq!(fake.articles().len(), 5);
        fake.set_down(false);
    };
    let (after, ()) = tokio::join!(after, up_again);
    assert!(after.iter().all(is_taken));
    assert_eq!(fake.articles().len(), 10);
}

#[tokio::test]
async fn pool_stalls() {
    let (fake, mut server) = start().await;
    fake.refuse_logins(ALWAYS);
    server.timing.stall = Duration::from_millis(300);
    let (pool, events) = pool(&fake, server, 2);
    let stalled = Stalled(LOGIN_REFUSED.to_owned());
    let started = Instant::now();
    let post = pool.post(article("1@a.net", b"")).await;
    assert_eq!(post, Err(stalled.clone()));
    assert!(started.elapsed() >= Duration::from_millis(300));
    // At once: the first look at it has the answer.
    let post = pool.post(article("2@a.net", b"")).now_or_never();
    assert_eq!(post, Some(Err(stalled.clone())));
    let stat = pool.stat("1@a.net".to_owned()).now_or_never();
    assert_eq!(stat, Some(Err(stalled.clone())));
    assert_eq!(stalled.to_string(), LOGIN_REFUSED);
    pool.close().await;
    assert_eq!(events.connected(), 0);
}

/// Articles that are never answered: the call ends with the stall, and
/// closing does not wait for the server either.
#[tokio::test]
async fn pool_stalls_in_flight() {
    let (fake, mut server) = start().await;
    fake.hang_at(Point::Stored, ALWAYS);
    server.timing.stall = Duration::from_millis(100);
    let limit = server.timing.answer;
    let (pool, events) = pool(&fake, server, 2);
    let started = Instant::now();
    let stalled = Stalled("no answer from the server".to_owned());
    let posts = post_all(&pool, "a", 1).await;
    assert_eq!(posts, [Err(stalled)]);
    pool.close().await;
    assert!(started.elapsed() < limit);
    assert_eq!((events.connected(), fake.articles().len()), (0, 1));
}

/// The server is down: an article waiting for it is given back at once, and
/// so is whatever comes later.
#[tokio::test]
async fn pool_halts() {
    let (fake, server) = start().await;
    fake.refuse_logins(ALWAYS);
    let (pool, events) = pool(&fake, server, 2);
    let halted = Stalled(LOGIN_REFUSED.to_owned());
    {
        let mut post = pin!(pool.post(article("1@a.net", b"")));
        assert_eq!(post.as_mut().now_or_never(), None);
        until(|| !events.failures().is_empty()).await;
        pool.halt();
        assert_eq!(post.now_or_never(), Some(Err(halted.clone())));
    }
    let post = pool.post(article("2@a.net", b"")).now_or_never();
    assert_eq!(post, Some(Err(halted.clone())));
    let stat = pool.stat("1@a.net".to_owned()).now_or_never();
    assert_eq!(stat, Some(Err(halted.clone())));
    // The server is back, and still nothing is posted.
    fake.refuse_logins(0);
    until(|| events.connected() == 2).await;
    let post = pool.post(article("3@a.net", b"")).now_or_never();
    assert_eq!(post, Some(Err(halted)));
    pool.close().await;
    assert_eq!((fake.count("POST"), fake.count("STAT")), (0, 0));
}

/// What a worker is sending is finished. The connection stays up until the
/// pool is closed.
#[tokio::test]
async fn pool_halts_after_the_article() {
    let (fake, server) = start().await;
    let (pool, events) = pool(&fake, server, 1);
    fake.slow_at(Point::Stored, 1, Duration::from_millis(50));
    let halt = async {
        until(|| fake.articles().len() == 1).await;
        pool.halt();
    };
    let (posts, ()) = tokio::join!(post_all(&pool, "a", 2), halt);
    assert!(is_taken(&posts[0]), "{posts:?}");
    assert!(posts[1].is_err(), "{posts:?}");
    assert_eq!(fake.posted(), ["0@a.net"]);
    assert_eq!(fake.articles().len(), 1);
    assert_eq!((events.connected(), fake.count("QUIT")), (1, 0));
    pool.close().await;
    until(|| fake.count("QUIT") == 1).await;
}

/// A `STAT` whose connection breaks is not asked again.
#[tokio::test]
async fn pool_halts_asking_again() {
    let (fake, server) = start().await;
    let (pool, events) = pool(&fake, server, 1);
    fake.hang_at(Point::Stat, 1);
    let halt = async {
        until(|| fake.count("STAT") == 1).await;
        pool.halt();
        fake.kick("");
    };
    let (stat, ()) = tokio::join!(pool.stat("1@a.net".to_owned()), halt);
    assert!(stat.is_err(), "{stat:?}");
    until(|| events.connected() == 1).await;
    assert_eq!(fake.count("STAT"), 1);
}

#[tokio::test]
async fn pool_recovers() {
    let (fake, server) = start().await;
    fake.refuse_logins(ALWAYS);
    let (pool, _) = pool(&fake, server, 2);
    let post = pool.post(article("1@a.net", b""));
    let accept = async {
        tokio::time::sleep(Duration::from_millis(150)).await;
        fake.refuse_logins(0);
    };
    let (post, ()) = tokio::join!(post, accept);
    assert!(is_taken(&post));
}

#[tokio::test]
async fn pool_idle_does_not_stall() {
    let (fake, mut server) = start().await;
    server.timing.stall = Duration::from_millis(100);
    let (pool, _) = pool(&fake, server, 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(is_taken(&pool.post(article("1@a.net", b"")).await));
}

/// The account the fake's settings carry is the one it has.
#[tokio::test]
async fn changed_password() {
    let (fake, mut server) = start().await;
    fake.set_account(USER, "another");
    assert_eq!(server.password, PASSWORD);
    let error = refusal(&fake, &server).await;
    assert!(matches!(error, NntpError::Refused(_)), "{error}");
    server.password = "another".to_owned();
    connect(&fake, &server).await;
}
