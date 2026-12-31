//! The news server: one connection (`Conn`), and a pool of them (`Pool`)
//! that keeps posting through outages.

mod conn;
mod pool;

use std::sync::Arc;
use std::time::Duration;

use rustls::crypto::aws_lc_rs;
use rustls::{ClientConfig, RootCertStore};

pub use conn::{Article, Conn, Reply};
pub use pool::{Pool, PoolEvent, Posted, Stalled};

/// Every wait and time limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// From the first packet through the login.
    pub connect: Duration,
    /// The longest the server may take over an answer, or over the next
    /// piece of an article being sent.
    pub answer: Duration,
    /// The wait after the first failure; it doubles with each one after.
    pub retry_first: Duration,
    pub retry_max: Duration,
    /// The pool gives up when the server took nothing for this long although
    /// there was something to do.
    pub stall: Duration,
    /// Between the last article and asking whether they are all there.
    pub check_wait: Duration,
    /// Before asking again for the articles that were not there. A server can
    /// show them late.
    pub recheck: Duration,
    /// How often what was posted is forced to the disk while posting.
    pub sync: Duration,
}

impl Default for Timing {
    fn default() -> Timing {
        Timing {
            connect: Duration::from_secs(30),
            answer: Duration::from_secs(60),
            retry_first: Duration::from_secs(1),
            retry_max: Duration::from_secs(60),
            stall: Duration::from_secs(30 * 60),
            check_wait: Duration::from_secs(5),
            recheck: Duration::from_secs(30),
            sync: Duration::from_secs(1),
        }
    }
}

/// A news server and the account on it. No `Debug`: it holds passwords.
#[derive(Clone)]
pub struct Server {
    /// A name or an address. The certificate has to be for it.
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    /// With a proxy there is never a direct connection.
    pub proxy: Option<Proxy>,
    pub timing: Timing,
}

/// A SOCKS5 proxy. An empty username is no login.
#[derive(Clone)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

#[derive(Debug, thiserror::Error)]
pub enum NntpError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("no answer from the server")]
    Timeout,
    #[error("proxy: {0}")]
    Proxy(String),
    /// The server said no, with this line.
    #[error("{0}")]
    Refused(String),
    /// The server said something that is no answer to what was asked.
    #[error("{0}")]
    Protocol(String),
}

/// The TLS settings for a server on the internet: the webpki roots on
/// aws-lc-rs. The provider is the config's own, nothing is installed for the
/// whole process.
pub fn tls() -> Arc<ClientConfig> {
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs has suites for TLS 1.2 and 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

/// The waits between tries: `retry_first`, doubled up to `retry_max`.
#[derive(Debug, Clone)]
pub struct Backoff {
    first: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    pub fn new(timing: &Timing) -> Backoff {
        Backoff {
            first: timing.retry_first,
            max: timing.retry_max,
            next: timing.retry_first,
        }
    }

    /// The wait after one more failure.
    #[expect(
        clippy::should_implement_trait,
        reason = "waits are taken one by one, never iterated over"
    )]
    pub fn next(&mut self) -> Duration {
        let wait = self.next;
        self.next = wait.saturating_mul(2).min(self.max);
        wait
    }

    /// Something worked: the next wait is the first again.
    pub fn reset(&mut self) {
        self.next = self.first;
    }
}

/// A wait in whole seconds, rounded up.
pub fn seconds(wait: Duration) -> u64 {
    wait.as_secs() + u64::from(wait.subsec_nanos() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing() {
        let timing = Timing::default();
        assert_eq!(timing.connect, Duration::from_secs(30));
        assert_eq!(timing.answer, Duration::from_secs(60));
        assert_eq!(timing.retry_first, Duration::from_secs(1));
        assert_eq!(timing.retry_max, Duration::from_secs(60));
        assert_eq!(timing.stall, Duration::from_secs(30 * 60));
        assert_eq!(timing.check_wait, Duration::from_secs(5));
        assert_eq!(timing.recheck, Duration::from_secs(30));
        assert_eq!(timing.sync, Duration::from_secs(1));
    }

    #[test]
    fn backoff() {
        let mut backoff = Backoff::new(&Timing::default());
        let waits: Vec<u64> = (0..8).map(|_| backoff.next().as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60]);
        backoff.reset();
        assert_eq!(backoff.next(), Duration::from_secs(1));
        assert_eq!(backoff.next(), Duration::from_secs(2));
    }

    #[test]
    fn whole_seconds() {
        assert_eq!(seconds(Duration::from_millis(10)), 1);
        assert_eq!(seconds(Duration::from_secs(1)), 1);
        assert_eq!(seconds(Duration::from_millis(1500)), 2);
        assert_eq!(seconds(Duration::from_secs(60)), 60);
    }
}
