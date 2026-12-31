//! One connection: connect, log in, `POST`, `STAT`, `BODY`.

use std::future::Future;
use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::time::Duration;

use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_socks::tcp::Socks5Stream;

use super::{NntpError, Proxy, Server};

/// An article is sent in pieces of this size, each with a time limit of its
/// own: a whole one may take a slow line longer than any answer.
const PIECE: usize = 16 * 1024;

/// No status line is longer. RFC 3977 allows 512 bytes.
const MAX_LINE: usize = 4 * 1024;

/// No body is longer. The largest article the config allows is 4,000,000
/// bytes, and yEnc at worst doubles that.
const MAX_BODY: usize = 16 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Article {
    pub from: String,
    pub groups: Vec<String>,
    pub subject: String,
    /// Without angle brackets.
    pub message_id: String,
    pub body: Vec<u8>,
}

/// A status line of the server, and the code it starts with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub code: u16,
    pub line: String,
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// One logged-in connection to a news server. After an I/O error or a
/// timeout, or a call dropped before its answer came, it refuses every later
/// command: drop it.
pub struct Conn {
    stream: Box<dyn Stream>,
    /// Bytes read and not used yet.
    buf: Vec<u8>,
    /// The longest the server may take over the next step.
    limit: Duration,
    /// Whether every answer was read to its end, so what comes next is the
    /// answer to the next command.
    is_in_step: bool,
}

/// `work`, given until `end`.
async fn by<T, E>(end: Instant, work: impl Future<Output = Result<T, E>>) -> Result<T, NntpError>
where
    NntpError: From<E>,
{
    let done = tokio::time::timeout_at(end, work).await;
    Ok(done.map_err(|_| NntpError::Timeout)??)
}

/// `work`, given at most `limit`.
async fn within<T, E>(
    limit: Duration,
    work: impl Future<Output = Result<T, E>>,
) -> Result<T, NntpError>
where
    NntpError: From<E>,
{
    by(Instant::now() + limit, work).await
}

/// The way to the server without TLS, through the proxy when there is one.
/// What goes wrong before the proxy has a connection to the server is the
/// proxy's error, also when it says nothing until `end`.
async fn dial(server: &Server, end: Instant) -> Result<TcpStream, NntpError> {
    let Some(proxy) = &server.proxy else {
        let target = (server.host.as_str(), server.port);
        return by(end, TcpStream::connect(target)).await;
    };
    match by(end, through(proxy, server)).await {
        Err(NntpError::Timeout) => Err(NntpError::Proxy("no answer".to_owned())),
        done => done,
    }
}

/// The connection to the server that the proxy makes. The proxy gets the host
/// as it is, so this machine looks up the proxy's name and no other. A proxy
/// answers in numbers: no error here repeats anything it was sent.
async fn through(proxy: &Proxy, server: &Server) -> Result<TcpStream, NntpError> {
    let target = (server.host.as_str(), server.port);
    let (username, password) = (&proxy.username, &proxy.password);
    let socket = TcpStream::connect((proxy.host.as_str(), proxy.port)).await;
    let socket = socket.map_err(|error| NntpError::Proxy(error.to_string()))?;
    let stream = if username.is_empty() {
        Socks5Stream::connect_with_socket(socket, target).await
    } else {
        Socks5Stream::connect_with_password_and_socket(socket, target, username, password).await
    };
    match stream {
        Ok(stream) => Ok(stream.into_inner()),
        Err(error) => Err(NntpError::Proxy(error.to_string())),
    }
}

/// Anything but one of `codes` is a refusal.
fn expect(reply: Reply, codes: &[u16]) -> Result<(), NntpError> {
    if codes.contains(&reply.code) {
        Ok(())
    } else {
        Err(NntpError::Refused(reply.line))
    }
}

/// The error without the password. The end of a line is cut off, so the
/// password may have lost the space at its own.
fn without(password: &str, error: NntpError) -> NntpError {
    let password = password.trim_end();
    match error {
        _ if password.is_empty() => error,
        NntpError::Refused(line) => NntpError::Refused(line.replace(password, "***")),
        NntpError::Protocol(line) => NntpError::Protocol(line.replace(password, "***")),
        _ => error,
    }
}

impl Conn {
    /// Connects, through the proxy when there is one, and logs in.
    pub async fn connect(server: &Server, tls: Arc<ClientConfig>) -> Result<Conn, NntpError> {
        let end = Instant::now() + server.timing.connect;
        let name = ServerName::try_from(server.host.clone()).map_err(|_| {
            let text = format!("not a host name: {}", server.host);
            io::Error::new(ErrorKind::InvalidInput, text)
        })?;
        let tcp = dial(server, end).await?;
        by(end, Conn::open(server, name, tls, tcp)).await
    }

    /// TLS and the login, on a connection to the server.
    async fn open(
        server: &Server,
        name: ServerName<'static>,
        tls: Arc<ClientConfig>,
        tcp: TcpStream,
    ) -> Result<Conn, NntpError> {
        // Without it the end of an article waits for the server to confirm
        // the rest.
        tcp.set_nodelay(true)?;
        let stream = TlsConnector::from(tls).connect(name, tcp).await?;
        let mut conn = Conn::over(stream, server.timing.connect);
        conn.login(&server.username, &server.password).await?;
        conn.limit = server.timing.answer;
        Ok(conn)
    }

    /// A connection on a stream that is ready for the greeting.
    pub(super) fn over(
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        limit: Duration,
    ) -> Conn {
        Conn {
            stream: Box::new(stream),
            buf: Vec::new(),
            limit,
            is_in_step: true,
        }
    }

    async fn login(&mut self, username: &str, password: &str) -> Result<(), NntpError> {
        expect(self.reply().await?, &[200, 201])?;
        let user = self.ask(&format!("AUTHINFO USER {username}")).await?;
        expect(user, &[381])?;
        let pass = self.ask(&format!("AUTHINFO PASS {password}")).await;
        // Some servers repeat the command they refuse.
        pass.and_then(|reply| expect(reply, &[281]))
            .map_err(|error| without(password, error))
    }

    /// Posts an article. Whatever the server answers is `Ok`: 240 took it.
    pub async fn post(&mut self, article: &Article) -> Result<Reply, NntpError> {
        self.start_post().await?;
        self.finish_post(article).await
    }

    /// Sends `POST`. When this fails, the server knows nothing of the
    /// article.
    pub(super) async fn start_post(&mut self) -> Result<(), NntpError> {
        self.send("POST").await
    }

    /// The rest of a post: the article, once the server asks for it.
    pub(super) async fn finish_post(&mut self, article: &Article) -> Result<Reply, NntpError> {
        let reply = self.reply().await?;
        if reply.code != 340 {
            return Ok(reply);
        }
        self.write(&render(article)).await?;
        self.reply().await
    }

    /// Whether the server has the article.
    pub async fn stat(&mut self, message_id: &str) -> Result<bool, NntpError> {
        let reply = self.ask(&format!("STAT <{message_id}>")).await?;
        match reply.code {
            223 => Ok(true),
            430 => Ok(false),
            _ => Err(NntpError::Protocol(reply.line)),
        }
    }

    /// The body of an article, or `None` when the server does not have it.
    pub async fn body(&mut self, message_id: &str) -> Result<Option<Vec<u8>>, NntpError> {
        let reply = self.ask(&format!("BODY <{message_id}>")).await?;
        match reply.code {
            222 => {}
            430 => return Ok(None),
            _ => return Err(NntpError::Protocol(reply.line)),
        }
        self.is_in_step = false;
        let text = self.text().await?;
        self.is_in_step = true;
        let mut body = Vec::with_capacity(text.len());
        for line in text.split_inclusive(|&byte| byte == b'\n') {
            body.extend_from_slice(line.strip_prefix(b".").unwrap_or(line));
        }
        Ok(Some(body))
    }

    /// The lines up to the final dot, without it and still dot-stuffed.
    async fn text(&mut self) -> Result<Vec<u8>, NntpError> {
        // No line of a text is a single dot, so the first one ends it, and
        // the server sends nothing after it.
        while self.buf != b".\r\n" && !self.buf.ends_with(b"\r\n.\r\n") {
            if self.buf.len() > MAX_BODY {
                return Err(NntpError::Protocol("a body without an end".to_owned()));
            }
            self.read().await?;
        }
        let mut text = std::mem::take(&mut self.buf);
        text.truncate(text.len() - 3);
        Ok(text)
    }

    /// Says goodbye, unless the connection is out of step already. Does not
    /// wait for the server's.
    pub async fn quit(mut self) {
        if self.send("QUIT").await.is_ok() {
            let _ = within(self.limit, self.stream.shutdown()).await;
        }
    }

    /// Waits, without a limit, until the server ends a connection nothing is
    /// asked on, and gives its last words.
    pub(super) async fn closed(&mut self) -> NntpError {
        let words = async {
            while self.buf.is_empty() {
                self.read_more().await?;
            }
            self.reply().await
        };
        match words.await {
            Ok(reply) => NntpError::Refused(reply.line),
            Err(error) => error,
        }
    }

    /// Sends a command and reads the status line of its answer.
    async fn ask(&mut self, command: &str) -> Result<Reply, NntpError> {
        self.send(command).await?;
        self.reply().await
    }

    async fn send(&mut self, command: &str) -> Result<(), NntpError> {
        if !self.is_in_step {
            let error = io::Error::new(ErrorKind::NotConnected, "an earlier command failed");
            return Err(error.into());
        }
        self.write(format!("{command}\r\n").as_bytes()).await
    }

    /// From the first byte sent until the answer is read, the connection is
    /// out of step.
    async fn write(&mut self, bytes: &[u8]) -> Result<(), NntpError> {
        self.is_in_step = false;
        for piece in bytes.chunks(PIECE) {
            within(self.limit, self.stream.write_all(piece)).await?;
        }
        within(self.limit, self.stream.flush()).await
    }

    async fn reply(&mut self) -> Result<Reply, NntpError> {
        let end = loop {
            if let Some(end) = self.buf.iter().position(|&byte| byte == b'\n') {
                break end;
            }
            if self.buf.len() > MAX_LINE {
                return Err(NntpError::Protocol("an answer without an end".to_owned()));
            }
            self.read().await?;
        };
        let line: Vec<u8> = self.buf.drain(..=end).collect();
        // It is shown in a terminal, so no control character gets through.
        let line = String::from_utf8_lossy(&line).replace(char::is_control, " ");
        let line = line.trim_end().to_owned();
        let Some(code) = line.get(..3).and_then(|code| code.parse().ok()) else {
            return Err(NntpError::Protocol(format!("not a news server: {line}")));
        };
        self.is_in_step = true;
        Ok(Reply { code, line })
    }

    async fn read(&mut self) -> Result<(), NntpError> {
        within(self.limit, self.read_more()).await
    }

    /// Reads what the server has sent, however long that takes.
    async fn read_more(&mut self) -> Result<(), NntpError> {
        match self.stream.read_buf(&mut self.buf).await {
            Ok(1..) => Ok(()),
            Err(error) if error.kind() != ErrorKind::UnexpectedEof => Err(error.into()),
            // With a TLS goodbye, or without.
            _ => {
                let text = "the server closed the connection";
                Err(io::Error::new(ErrorKind::UnexpectedEof, text).into())
            }
        }
    }
}

/// An article as it is sent: four headers, the body dot-stuffed, the final
/// dot.
fn render(article: &Article) -> Vec<u8> {
    let mut text = format!(
        "From: {}\r\nNewsgroups: {}\r\nSubject: {}\r\nMessage-ID: <{}>\r\n\r\n",
        article.from,
        article.groups.join(","),
        article.subject,
        article.message_id,
    )
    .into_bytes();
    for line in article.body.split_inclusive(|&byte| byte == b'\n') {
        if line.starts_with(b".") {
            text.push(b'.');
        }
        text.extend_from_slice(line);
    }
    if !article.body.is_empty() && !article.body.ends_with(b"\r\n") {
        text.extend_from_slice(b"\r\n");
    }
    text.extend_from_slice(b".\r\n");
    text
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::{ReadBuf, duplex, join, repeat, sink};
    use tokio::time::sleep;

    use super::*;

    const LIMIT: Duration = Duration::from_secs(1);

    /// The reply read from what a server sent.
    async fn reply(sent: &[u8]) -> Result<Reply, NntpError> {
        let (ours, mut theirs) = duplex(64 * 1024);
        theirs.write_all(sent).await?;
        Conn::over(ours, LIMIT).reply().await
    }

    #[tokio::test]
    async fn replies() {
        let one = reply(b"200 ready\r\n201 next\r\n").await;
        let ready = Reply {
            code: 200,
            line: "200 ready".to_owned(),
        };
        assert_eq!(one.expect("a reply"), ready);
        // Nothing that would change the colours of a terminal, or its title.
        let one = reply(b"400 \x1b[31mred\x07 \xff\r\n").await;
        assert_eq!(one.expect("a reply").line, "400  [31mred  \u{fffd}");
    }

    #[tokio::test]
    async fn no_news_server() {
        for (sent, text) in [
            ("SSH-2.0\r\n", "not a news server: SSH-2.0"),
            ("\r\n", "not a news server: "),
        ] {
            let error = reply(sent.as_bytes()).await.expect_err("no reply");
            assert!(matches!(error, NntpError::Protocol(_)));
            assert_eq!(error.to_string(), text);
        }
        let error = reply(&[b'2'; MAX_LINE + 1]).await.expect_err("no reply");
        assert_eq!(error.to_string(), "an answer without an end");
    }

    /// The body read from what a server sent.
    async fn body(sent: impl AsyncRead + Unpin + Send + 'static) -> Result<Vec<u8>, NntpError> {
        let mut conn = Conn::over(join(sent, sink()), LIMIT);
        conn.body("1@a.net").await.map(Option::unwrap_or_default)
    }

    #[tokio::test]
    async fn bodies() {
        let empty = body(&b"222 0\r\n.\r\n"[..]).await;
        assert_eq!(empty.expect("a body"), b"");
        let some = body(&b"222 0\r\na\r\n..b\r\n.\r\n"[..]).await;
        assert_eq!(some.expect("a body"), b"a\r\n.b\r\n");
        let endless = repeat(b'x').take(2 * MAX_BODY as u64);
        let endless = body(b"222 0\r\n".chain(endless)).await;
        let error = endless.expect_err("no end");
        assert_eq!(error.to_string(), "a body without an end");
    }

    /// What a login says that the server refuses with this answer to the
    /// password.
    async fn refused(password: &str, answer: &str) -> [String; 2] {
        let (ours, mut theirs) = duplex(1024);
        let sent = format!("200 ready\r\n381 Password\r\n{answer}\r\n");
        theirs.write_all(sent.as_bytes()).await.expect("room");
        let mut conn = Conn::over(ours, LIMIT);
        let error = conn.login("user", password).await.expect_err("no login");
        [error.to_string(), format!("{error:?}")]
    }

    /// Some servers repeat the command they refuse. The error is shown and
    /// logged.
    #[tokio::test]
    async fn password_stays_out() {
        let answer = "500 Unknown command: AUTHINFO PASS pass word";
        let [shown, debug] = refused("pass word", answer).await;
        assert_eq!(shown, "500 Unknown command: AUTHINFO PASS ***");
        assert!(!debug.contains("pass word"), "{debug}");
        // An answer without a code, and the space at the end cut off.
        let [shown, debug] = refused("pass word ", "AUTHINFO PASS pass word ").await;
        assert_eq!(shown, "not a news server: AUTHINFO PASS ***");
        assert!(!debug.contains("pass word"), "{debug}");
        // Nothing to hide.
        let [shown, _] = refused("", "481 No").await;
        assert_eq!(shown, "481 No");
    }

    /// The connection breaks while the password is on its way.
    #[tokio::test]
    async fn login_breaks() {
        let sent = &b"200 ready\r\n381 Password\r\n"[..];
        let mut conn = Conn::over(join(sent, sink()), LIMIT);
        let error = conn.login("user", "word").await.expect_err("no login");
        assert_eq!(error.to_string(), "the server closed the connection");
    }

    /// A stream that ends with this error.
    struct Fails(ErrorKind);

    impl AsyncRead for Fails {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(self.0.into()))
        }
    }

    /// What a connection says that breaks before the answer.
    async fn broken(stream: impl AsyncRead + Unpin + Send + 'static) -> String {
        let mut conn = Conn::over(join(stream, sink()), LIMIT);
        let error = conn.stat("1@a.net").await.expect_err("no answer");
        assert!(matches!(error, NntpError::Io(_)));
        error.to_string()
    }

    #[tokio::test]
    async fn broken_connections() {
        let closed = "the server closed the connection";
        assert_eq!(broken(tokio::io::empty()).await, closed);
        assert_eq!(broken(Fails(ErrorKind::UnexpectedEof)).await, closed);
        let reset = broken(Fails(ErrorKind::ConnectionReset)).await;
        assert_eq!(reset, "connection reset");
    }

    /// On a slow line an article takes longer than the limit of an answer.
    /// That is no timeout as long as it moves.
    #[tokio::test(start_paused = true)]
    async fn slow_line() {
        let (ours, mut theirs) = duplex(1024);
        let mut conn = Conn::over(ours, LIMIT);
        let article = Article {
            from: "a".to_owned(),
            groups: vec!["b".to_owned()],
            subject: "c".to_owned(),
            message_id: "1@a.net".to_owned(),
            body: vec![b'x'; 5 * PIECE],
        };
        let started = Instant::now();
        let slow = async {
            theirs.write_all(b"340 Send\r\n").await?;
            let mut seen = Vec::new();
            while !seen.ends_with(b"\r\n.\r\n") {
                sleep(LIMIT / 20).await;
                let mut some = [0; 1024];
                let len = theirs.read(&mut some).await?;
                seen.extend_from_slice(&some[..len]);
            }
            Ok(theirs.write_all(b"240 Got it\r\n").await?)
        };
        let done = tokio::try_join!(conn.finish_post(&article), slow);
        assert_eq!(done.expect("an answer").0.code, 240);
        assert!(started.elapsed() > 2 * LIMIT);
    }

    /// The server stops reading in the middle of an article.
    #[tokio::test(start_paused = true)]
    async fn stuck_line() {
        let (ours, _theirs) = duplex(1024);
        let mut conn = Conn::over(ours, LIMIT);
        let error = conn.write(&[b'x'; 2048]).await.expect_err("stuck");
        assert!(matches!(error, NntpError::Timeout), "{error}");
    }
}
