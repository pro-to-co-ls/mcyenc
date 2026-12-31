//! A fake SOCKS5 proxy.
//!
//! It records the target it was asked for, then connects to the one address
//! the test gave it, whatever the target was, and copies bytes both ways.
//! Clones share one state.
//!
//! ```ignore
//! let socks = FakeSocks::new(news_addr);
//! let addr = socks.start().await;
//! server.proxy = Some(socks.proxy(addr));
//! // ... connect
//! assert_eq!(socks.asked()[0].target, Target::Name("news.example".into()));
//! ```
//!
//! - `require(user, password)`: only this login gets through; `proxy(addr)`
//!   then carries it
//! - `refuse()`: every target is refused ("not allowed by ruleset")

use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};

use mcyenc::nntp::Proxy;
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Name(String),
    Address(IpAddr),
}

/// One request that came.
#[derive(Clone, Debug, PartialEq)]
pub struct Asked {
    pub target: Target,
    pub port: u16,
    /// Username and password, when the proxy requires them.
    pub login: Option<(String, String)>,
}

#[derive(Clone)]
pub struct FakeSocks {
    state: Arc<Mutex<State>>,
}

struct State {
    to: SocketAddr,
    login: Option<(String, String)>,
    is_refusing: bool,
    asked: Vec<Asked>,
}

impl FakeSocks {
    /// A proxy whose every connection ends at `to`.
    pub fn new(to: SocketAddr) -> FakeSocks {
        FakeSocks {
            state: Arc::new(Mutex::new(State {
                to,
                login: None,
                is_refusing: false,
                asked: Vec::new(),
            })),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("the fake proxy's state")
    }

    /// Listens on 127.0.0.1 until the test's runtime ends.
    pub async fn start(&self) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 127.0.0.1");
        let addr = listener.local_addr().expect("the listener's address");
        let socks = self.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let socks = socks.clone();
                tokio::spawn(async move {
                    let _ = socks.serve(tcp).await;
                });
            }
        });
        addr
    }

    /// The client's settings for this proxy listening at `addr`.
    pub fn proxy(&self, addr: SocketAddr) -> Proxy {
        let (username, password) = self.state().login.clone().unwrap_or_default();
        Proxy {
            host: addr.ip().to_string(),
            port: addr.port(),
            username,
            password,
        }
    }

    pub fn require(&self, user: &str, password: &str) {
        self.state().login = Some((user.to_owned(), password.to_owned()));
    }

    pub fn refuse(&self) {
        self.state().is_refusing = true;
    }

    /// The requests that got past the login, in order.
    pub fn asked(&self) -> Vec<Asked> {
        self.state().asked.clone()
    }

    async fn serve(&self, mut tcp: TcpStream) -> io::Result<()> {
        // RFC 1928: version, then the login methods the client can do.
        let _version = tcp.read_u8().await?;
        let methods = read_short(&mut tcp).await?;
        let wanted = self.state().login.clone();
        let method = if wanted.is_some() { 2 } else { 0 };
        if !methods.contains(&method) {
            return tcp.write_all(&[5, 0xff]).await;
        }
        tcp.write_all(&[5, method]).await?;
        if let Some(wanted) = &wanted {
            // RFC 1929: version, username, password.
            let _version = tcp.read_u8().await?;
            let user = read_short(&mut tcp).await?;
            let password = read_short(&mut tcp).await?;
            if (user.as_slice(), password.as_slice()) != (wanted.0.as_bytes(), wanted.1.as_bytes())
            {
                return tcp.write_all(&[1, 1]).await;
            }
            tcp.write_all(&[1, 0]).await?;
        }
        // Version, command, reserved, the kind of address.
        let mut request = [0; 4];
        tcp.read_exact(&mut request).await?;
        let target = match request[3] {
            1 => Target::Address(Ipv4Addr::from(tcp.read_u32().await?).into()),
            3 => Target::Name(String::from_utf8_lossy(&read_short(&mut tcp).await?).into_owned()),
            4 => Target::Address(Ipv6Addr::from(tcp.read_u128().await?).into()),
            _ => return Err(ErrorKind::InvalidData.into()),
        };
        let port = tcp.read_u16().await?;
        let (to, is_refusing) = {
            let mut state = self.state();
            state.asked.push(Asked {
                target,
                port,
                login: wanted,
            });
            (state.to, state.is_refusing)
        };
        if is_refusing {
            return tcp.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        }
        let mut out = TcpStream::connect(to).await?;
        tcp.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        copy_bidirectional(&mut tcp, &mut out).await?;
        Ok(())
    }
}

/// Bytes with their count in front.
async fn read_short(tcp: &mut TcpStream) -> io::Result<Vec<u8>> {
    let len = tcp.read_u8().await?;
    let mut bytes = vec![0; len.into()];
    tcp.read_exact(&mut bytes).await?;
    Ok(bytes)
}
