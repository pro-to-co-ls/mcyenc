//! The terminal around `ui::drive`, the command line and the exit status.

use std::env;
use std::error::Error;
use std::io::{IsTerminal, stdin, stdout};
use std::process::ExitCode;
use std::{panic, thread};

use crossterm::event::EventStream;
use mcyenc::cli::{self, Cli};
use mcyenc::dirs::{self, Env};
use mcyenc::events::Summary;
use mcyenc::log::Log;
use mcyenc::nntp::{self, Timing};
use mcyenc::ui::drive::{Deps, drive, exit_status, keys, panic_hook};
use mcyenc::ui::summary_text;
use tokio::runtime::Runtime;

fn main() -> ExitCode {
    let args = env::args_os().skip(1);
    match cli::parse(args.map(|arg| arg.to_string_lossy().into_owned())) {
        Cli::Run => return run(),
        Cli::Help => println!("{}", cli::help()),
        Cli::Version => println!("{}", cli::version()),
        Cli::Unknown(arg) => {
            eprintln!("Unknown argument: {arg}");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}

fn run() -> ExitCode {
    if !stdin().is_terminal() || !stdout().is_terminal() {
        eprintln!("mcyenc needs a terminal");
        return ExitCode::FAILURE;
    }
    match on_screen() {
        Ok(summary) => {
            if let Some(summary) = &summary {
                println!("{}", summary_text(summary));
            }
            ExitCode::from(exit_status(summary.as_ref()))
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Everything between setting up the terminal and restoring it.
fn on_screen() -> Result<Option<Summary>, Box<dyn Error>> {
    let dirs = dirs::resolve(&Env::from_process())?;
    let log = Log::open(&dirs.state);
    let deps = Deps {
        log: log.map_err(|error| format!("{}: {error}", dirs.state.display()))?,
        dirs,
        home: env::home_dir(),
        tls: nntp::tls(),
        timing: Timing::default(),
    };
    let log = deps.log.clone();
    let runtime = Runtime::new()?;
    let ended = runtime.block_on(async {
        #[cfg(unix)]
        end_on_signals()?;
        // Raw mode, the alternate screen, and a panic hook that restores both
        // before the message is printed.
        let mut terminal = ratatui::try_init()?;
        let restoring = panic::take_hook();
        panic::set_hook(panic_hook(thread::current().id(), log, restoring));
        Ok(drive(&mut terminal, keys(EventStream::new()), deps).await?)
    });
    ratatui::restore();
    // Without waiting for what still runs, like the lookup of a name.
    runtime.shutdown_background();
    ended
}

/// `kill`, with SIGINT too, and a terminal window that is closed end the
/// program at once, with the terminal restored. The run is not stopped first:
/// what is on the disk is made for a kill. Ctrl-C is a key here and no signal.
#[cfg(unix)]
fn end_on_signals() -> std::io::Result<()> {
    use crossterm::{cursor::Show, execute};
    use std::time::Duration;
    use tokio::signal::unix::{SignalKind, signal};

    let kinds = [
        SignalKind::interrupt(),
        SignalKind::terminate(),
        SignalKind::hangup(),
    ];
    for kind in kinds {
        let mut signals = signal(kind)?;
        tokio::spawn(async move {
            signals.recv().await;
            // A terminal that takes no more output does not hold it up.
            let restored = tokio::task::spawn_blocking(|| {
                let _ = ratatui::try_restore();
                // The run screen hides it.
                execute!(stdout(), Show)
            });
            let _ = tokio::time::timeout(Duration::from_secs(1), restored).await;
            std::process::exit(128 + kind.as_raw_value());
        });
    }
    Ok(())
}
