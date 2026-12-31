//! The loop between the terminal, the screens and the run: keys, answers of
//! the news server and events of the run go into the `App`, what it asks for
//! is done, and the terminal shows it.

use std::future::ready;
use std::mem::discriminant;
use std::ops::ControlFlow;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use crossterm::event::{Event as TerminalEvent, KeyCode, KeyEvent, KeyModifiers};
use futures_util::future::{BoxFuture, OptionFuture};
use futures_util::{FutureExt, Stream, StreamExt, stream};
use ratatui::Terminal;
use ratatui::backend::Backend;
use rustls::ClientConfig;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use super::{Action, App, path};
use crate::config::{self, Config, ConfigError};
use crate::dirs::Dirs;
use crate::events::{Event, Summary};
use crate::log::Log;
use crate::nntp::Timing;
use crate::run::{self, Setup};

/// The longest the screen stays as it is while a run goes on.
const TICK: Duration = Duration::from_millis(100);

/// The most keys taken between two draws. Only a long paste has more.
const TYPED: usize = 1024;

pub struct Deps {
    pub dirs: Dirs,
    /// What a leading `~` in a folder stands for.
    pub home: Option<PathBuf>,
    pub tls: Arc<ClientConfig>,
    pub timing: Timing,
    pub log: Log,
}

#[derive(Debug, thiserror::Error)]
pub enum DriveError {
    /// The settings cannot be read or written. The error names the file.
    #[error(transparent)]
    Config(ConfigError),
    /// The settings hold something wrong.
    #[error("{}: {error}", path.display())]
    Broken { path: PathBuf, error: ConfigError },
    #[error("terminal: {0}")]
    Terminal(String),
    /// The run panicked. The panic hook wrote to this file why.
    #[error("upload: internal error, see {}", log.display())]
    Run { log: PathBuf },
}

/// Whether it was the login with the saved config at the start, and how it
/// ended.
type Login = (bool, Result<(), String>);

/// Shows the screens and does what they ask for, until the user leaves
/// (`None`) or a run has ended. The end of `keys` counts as Ctrl-C.
pub async fn drive<B, K>(
    terminal: &mut Terminal<B>,
    keys: K,
    deps: Deps,
) -> Result<Option<Summary>, DriveError>
where
    B: Backend,
    K: Stream<Item = TerminalEvent> + Unpin,
{
    let mut driver = Driver::new(deps)?;
    // No run goes on without its screen, whatever ends the loop: this stops
    // it after a panic too.
    let stop = driver.stop.clone().drop_guard();
    let ended = driver.show(terminal, keys).await;
    drop(stop);
    if let Some(run) = driver.run {
        // Articles being sent get their answer, and the journal is synced.
        // Why the loop ended says more than how the run did.
        let _ = run.await;
    }
    ended
}

/// What a terminal sends, up to the first error: one that cannot be read is
/// gone.
pub fn keys<E>(
    events: impl Stream<Item = Result<TerminalEvent, E>> + Unpin,
) -> impl Stream<Item = TerminalEvent> + Unpin {
    events.scan((), |(), event| ready(event.ok()))
}

/// The exit status after `drive`: 1 when something is left to upload.
pub fn exit_status(summary: Option<&Summary>) -> u8 {
    let is_left = |summary: &Summary| !summary.failed.is_empty() || summary.stopped.is_some();
    summary.is_some_and(is_left).into()
}

/// A panic hook, as `std::panic` takes it.
type Hook = Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync>;

/// The panic hook of the program. A panic on the thread `main`, which draws,
/// goes to `show`. Any other one leaves the screen alone, since the program
/// may go on, and is a line in the log.
pub fn panic_hook(main: ThreadId, log: Log, show: Hook) -> Hook {
    Box::new(move |info| {
        if thread::current().id() == main {
            show(info);
        } else {
            log.line(&format!("panic: {info}"));
        }
    })
}

struct Driver {
    deps: Deps,
    app: App,
    /// The login the screen waits for. Dropping it closes its connection.
    login: Option<BoxFuture<'static, Login>>,
    /// The run, until it has ended.
    run: Option<JoinHandle<Summary>>,
    stop: CancellationToken,
    /// What the run reports, and when it did.
    report: UnboundedSender<(Event, Instant)>,
    events: UnboundedReceiver<(Event, Instant)>,
}

impl Driver {
    fn new(deps: Deps) -> Result<Driver, DriveError> {
        let path = config_file(&deps.dirs);
        let config = config::load(&path).map_err(|error| match error {
            ConfigError::Io { .. } => DriveError::Config(error),
            _ => DriveError::Broken { path, error },
        })?;
        let config = config.unwrap_or_default();
        let (report, events) = unbounded_channel();
        let app = App::new(config.clone(), deps.home.clone(), deps.dirs.staging.clone());
        let mut driver = Driver {
            deps,
            app,
            login: None,
            run: None,
            stop: CancellationToken::new(),
            report,
            events,
        };
        if config.has_server() {
            driver.log_in(config, true);
        }
        Ok(driver)
    }

    async fn show<B, K>(
        &mut self,
        terminal: &mut Terminal<B>,
        keys: K,
    ) -> Result<Option<Summary>, DriveError>
    where
        B: Backend,
        K: Stream<Item = TerminalEvent> + Unpin,
    {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let last = stream::once(ready(TerminalEvent::Key(ctrl_c)));
        let keys = keys.chain(last).chain(stream::pending());
        // Each time all that are waiting.
        let mut keys = keys.ready_chunks(TYPED);
        loop {
            self.take_events();
            let drawn = terminal.draw(|frame| self.app.draw(frame));
            drawn.map_err(|error| DriveError::Terminal(error.to_string()))?;
            // An event does not end the wait: a run sends them by the
            // thousand, and the next tick draws them all at once.
            tokio::select! {
                Some(typed) = keys.next() => {
                    for event in typed {
                        if self.on_input(event)?.is_break() {
                            return Ok(None);
                        }
                    }
                }
                Some(login) = OptionFuture::from(self.login.as_mut()) => self.on_login(login)?,
                Some(ended) = OptionFuture::from(self.run.as_mut()) => {
                    self.run = None;
                    let log = self.deps.dirs.state.join("mcyenc.log");
                    return ended.map(Some).map_err(|_| DriveError::Run { log });
                }
                () = sleep(TICK) => {}
            }
        }
    }

    fn take_events(&mut self) {
        while let Ok((event, at)) = self.events.try_recv() {
            self.app.on_event(event, at);
        }
        self.app.on_tick(Instant::now());
    }

    /// `Break`: the user leaves.
    fn on_input(&mut self, event: TerminalEvent) -> Result<ControlFlow<()>, DriveError> {
        // All a new size needs is the draw that follows.
        let TerminalEvent::Key(key) = event else {
            return Ok(ControlFlow::Continue(()));
        };
        let screen = discriminant(&self.app.view);
        let action = self.app.on_key(key);
        // A login answers the screen it was started on, and no other.
        if discriminant(&self.app.view) != screen {
            self.login = None;
        }
        match action {
            Action::None => {}
            Action::Quit => return Ok(ControlFlow::Break(())),
            Action::Login(config) => self.log_in(config, false),
            Action::Start {
                config,
                parent,
                destination,
                staging,
            } => {
                self.save(&config)?;
                // Both are there by now, and spelled as the environment has
                // them. The run compares them with folders on the disk.
                let own = |folder: &Path| path::normal(&path::absolute(folder.to_owned()));
                let dirs = &self.deps.dirs;
                let (state, config_folder) = (own(&dirs.state), own(&dirs.config));
                self.start(Setup {
                    config,
                    parent,
                    destination,
                    staging,
                    state,
                    config_folder,
                    tls: self.deps.tls.clone(),
                    timing: self.deps.timing,
                    free_space: Arc::new(|folder| fs4::available_space(folder)),
                    log: self.deps.log.clone(),
                });
            }
            Action::Stop => self.stop.cancel(),
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Starts a login. One that is still running ends without an answer.
    fn log_in(&mut self, config: Config, is_saved: bool) {
        let (tls, timing) = (self.deps.tls.clone(), self.deps.timing);
        let login = async move { (is_saved, run::login(&config, tls, timing).await) };
        self.login = Some(login.boxed());
    }

    fn on_login(&mut self, (is_saved, result): Login) -> Result<(), DriveError> {
        self.login = None;
        if let Err(reason) = &result {
            self.deps.log.line(reason);
        }
        match result {
            Ok(()) if is_saved => {}
            Err(reason) if is_saved => self.app.login_refused(reason),
            Ok(()) => {
                self.app.on_login(Ok(()));
                self.save(self.app.config())?;
            }
            refused => {
                self.app.on_login(refused);
            }
        }
        Ok(())
    }

    fn save(&self, config: &Config) -> Result<(), DriveError> {
        config::save(&config_file(&self.deps.dirs), config).map_err(DriveError::Config)
    }

    fn start(&mut self, setup: Setup) {
        let report = self.report.clone();
        let report = move |event| {
            // Nobody listens any more once the loop has ended.
            let _ = report.send((event, Instant::now()));
        };
        let run = run::run(setup, Arc::new(report), self.stop.clone());
        self.run = Some(tokio::spawn(run));
    }
}

fn config_file(dirs: &Dirs) -> PathBuf {
    dirs.config.join("config.toml")
}

#[cfg(test)]
mod tests {
    use super::super::testing::{assert_shows, drawn, saved};
    use super::super::{Run, View};
    use super::*;
    use ratatui::backend::TestBackend;

    /// A driver on the run screen, without a run.
    fn on_the_run_screen() -> Driver {
        let dir = tempfile::tempdir().unwrap();
        let mut driver = Driver::new(Deps {
            dirs: Dirs {
                config: dir.path().join("config"),
                state: dir.path().join("state"),
                staging: dir.path().join("staging"),
            },
            home: None,
            tls: crate::nntp::tls(),
            timing: Timing::default(),
            log: Log::discard(),
        })
        .unwrap();
        let run = Run::new(saved().server.host, 10, "/media/out".into());
        driver.app.view = View::Run(Box::new(run));
        driver
    }

    #[test]
    fn every_waiting_event_is_taken() {
        let mut driver = on_the_run_screen();
        for _ in 0..3000 {
            driver
                .report
                .send((Event::Skipped, Instant::now()))
                .unwrap();
        }
        driver.take_events();
        assert_shows(&drawn(&driver.app), "3,000 already uploaded");
    }

    /// An event counts from when it was sent, and time goes on without one.
    #[test]
    fn time_goes_on_between_events() {
        let mut driver = on_the_run_screen();
        let waiting = Event::Waiting {
            seconds: 32,
            reason: "timed out".to_owned(),
        };
        let earlier = Instant::now() - Duration::from_secs(2);
        driver.report.send((waiting, earlier)).unwrap();
        driver.take_events();
        assert_shows(&drawn(&driver.app), "next try in 30 s");
    }

    /// Its last event never comes.
    #[tokio::test]
    async fn a_run_that_panics_ends_the_loop() {
        let mut driver = on_the_run_screen();
        driver.run = Some(tokio::spawn(async { panic!("broken") }));
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let ended = driver.show(&mut terminal, stream::pending()).await;
        let error = ended.unwrap_err().to_string();
        let log = driver.deps.dirs.state.join("mcyenc.log");
        let expected = format!("upload: internal error, see {}", log.display());
        assert_eq!(error, expected);
    }
}
