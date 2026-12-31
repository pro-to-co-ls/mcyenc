//! The screens, as a state machine: keys and events go in, actions come out,
//! and what it holds can be drawn at any time.

pub mod drive;
mod folders;
pub mod path;
mod run;
mod server;
mod summary;

pub use summary::summary_text;

use std::path::PathBuf;
use std::time::Instant;

use crossterm::event::{Event as TerminalEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Padding, Paragraph, Wrap};
use tui_input::Input;
use tui_input::backend::crossterm::EventHandler;

use crate::config::Config;
use crate::events::{Event, Summary};
use folders::Folders;
use run::Run;
use server::Server;

/// What the caller has to do after a key.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    None,
    Quit,
    /// Log in with this config and hand the answer to `App::on_login`. A
    /// login that is still running is of no interest any more.
    Login(Config),
    /// Save the config, which holds the three folders, and start the run.
    Start {
        config: Config,
        parent: PathBuf,
        destination: PathBuf,
        staging: PathBuf,
    },
    /// Stop the run. Its last event is still `Event::Finished`.
    Stop,
}

enum View {
    Server(Box<Server>),
    Folders,
    Run(Box<Run>),
}

pub struct App {
    config: Config,
    home: Option<PathBuf>,
    folders: Folders,
    view: View,
}

impl App {
    /// Opens on the server screen without a saved server, else on folders.
    pub fn new(config: Config, home: Option<PathBuf>, default_staging: PathBuf) -> App {
        let view = if config.has_server() {
            View::Folders
        } else {
            View::Server(Box::new(Server::new(&config, false)))
        };
        App {
            folders: Folders::new(&config.folders, &default_staging),
            config,
            home,
            view,
        }
    }

    /// The saved login did not work at the start: back to the server screen,
    /// with the line that says why.
    pub fn login_refused(&mut self, line: String) {
        let mut server = Server::new(&self.config, false);
        server.refuse(line);
        self.view = View::Server(Box::new(server));
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        if key.kind != KeyEventKind::Press {
            return Action::None;
        }
        let is_ctrl_c =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        match &mut self.view {
            View::Run(run) if is_ctrl_c || key.code == KeyCode::Char('q') => run.stop(),
            View::Run(_) => Action::None,
            _ if is_ctrl_c => Action::Quit,
            View::Server(server) if key.code == KeyCode::Esc => {
                if !server.is_over_folders() {
                    return Action::Quit;
                }
                self.view = View::Folders;
                Action::None
            }
            View::Server(server) => server.on_key(key),
            View::Folders => self.on_folders_key(key),
        }
    }

    fn on_folders_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Esc => return Action::Quit,
            KeyCode::F(2) => self.view = View::Server(Box::new(Server::new(&self.config, true))),
            KeyCode::Enter => {
                let home = self.home.as_deref();
                if let Some((config, [parent, destination, staging])) =
                    self.folders.prepare(&self.config, home)
                {
                    self.config = config;
                    let server = &self.config.server;
                    let run = Run::new(server.host.clone(), server.connections, parent.clone());
                    self.view = View::Run(Box::new(run));
                    return Action::Start {
                        config: self.config.clone(),
                        parent,
                        destination,
                        staging,
                    };
                }
            }
            _ => self.folders.on_key(key, self.home.as_deref()),
        }
        Action::None
    }

    /// The answer to `Action::Login`. After `Ok` the config is the one that
    /// logged in, for the caller to save. An answer nobody waits for any more
    /// (Esc) changes nothing.
    pub fn on_login(&mut self, result: Result<(), String>) -> Action {
        if let View::Server(server) = &mut self.view
            && let Some(config) = server.on_login(result)
        {
            self.config = config;
            self.view = View::Folders;
        }
        Action::None
    }

    pub fn on_event(&mut self, event: Event, now: Instant) {
        if let View::Run(run) = &mut self.view {
            run.on_event(event, now);
        }
    }

    /// Lets the speed fall and the wait count down while no event arrives.
    pub fn on_tick(&mut self, now: Instant) {
        if let View::Run(run) = &mut self.view {
            run.on_tick(now);
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// What `Event::Finished` brought.
    pub fn summary(&self) -> Option<&Summary> {
        match &self.view {
            View::Run(run) => run.summary(),
            _ => None,
        }
    }

    pub fn draw(&self, frame: &mut Frame) {
        match &self.view {
            View::Server(server) => server.draw(frame),
            View::Folders => self.folders.draw(frame),
            View::Run(run) => run.draw(frame),
        }
    }
}

/// Draws the frame around a screen and gives the area inside.
fn panel(frame: &mut Frame, block: Block) -> Rect {
    let block = block.padding(Padding::horizontal(1));
    let inner = block.inner(frame.area());
    frame.render_widget(block, frame.area());
    inner
}

/// A line that says what went wrong.
fn problem(text: &str) -> Line<'_> {
    Line::styled(text, Style::new().fg(Color::Red))
}

/// The columns the labels of a form take.
const LABEL_WIDTH: u16 = 16;

struct Field {
    label: &'static str,
    input: Input,
    /// Drawn as dots.
    is_secret: bool,
}

impl Field {
    fn new(label: &'static str, value: impl Into<String>) -> Field {
        Field {
            label,
            input: Input::new(value.into()),
            is_secret: false,
        }
    }

    fn secret(label: &'static str, value: impl Into<String>) -> Field {
        Field {
            is_secret: true,
            ..Field::new(label, value)
        }
    }

    fn draw(&self, frame: &mut Frame, area: Rect, has_cursor: bool) {
        let columns = [Constraint::Length(LABEL_WIDTH), Constraint::Min(1)];
        let [label, value] = Layout::horizontal(columns).areas(area);
        let mut style = Style::new();
        if has_cursor {
            style = style.bold();
        }
        frame.render_widget(Line::styled(self.label, style), label);

        let mut input = self.input.clone();
        if self.is_secret {
            let dots = "\u{2022}".repeat(input.value().chars().count());
            input = Input::new(dots).with_cursor(input.cursor());
        }
        // One column stays free for the cursor behind the last letter.
        let scroll = input.visual_scroll(usize::from(value.width.saturating_sub(1)));
        let text = Paragraph::new(input.value()).scroll((0, columns_of(scroll)));
        frame.render_widget(text, value);
        if has_cursor && !value.is_empty() {
            let column = columns_of(input.visual_cursor().saturating_sub(scroll));
            frame.set_cursor_position((value.x.saturating_add(column), value.y));
        }
    }
}

/// A width in the unit the terminal counts in.
fn columns_of(width: usize) -> u16 {
    u16::try_from(width).unwrap_or(u16::MAX)
}

/// Labelled fields below each other, one of them with the cursor.
struct Form<const N: usize> {
    fields: [Field; N],
    at: usize,
}

impl<const N: usize> Form<N> {
    fn new(fields: [Field; N]) -> Form<N> {
        Form { fields, at: 0 }
    }

    fn values(&self) -> [&str; N] {
        self.fields.each_ref().map(|field| field.input.value())
    }

    /// The input with the cursor.
    fn input(&mut self) -> &mut Input {
        &mut self.fields[self.at].input
    }

    fn on_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Down | KeyCode::Tab => self.at = (self.at + 1) % N,
            KeyCode::Up | KeyCode::BackTab => self.at = (self.at + N - 1) % N,
            _ => {
                self.input().handle_event(&TerminalEvent::Key(key));
            }
        }
    }

    /// The fields and, below them, `notes`. Where the rows do not suffice for
    /// all fields, the ones up to the cursor are drawn.
    fn draw(&self, frame: &mut Frame, area: Rect, notes: Vec<Line>) {
        let rows = [
            Constraint::Length(columns_of(N)),
            Constraint::Min(columns_of(notes.len())),
        ];
        let [fields, below] = Layout::vertical(rows).areas(area);
        let first = (self.at + 1).saturating_sub(usize::from(fields.height));
        let shown = self.fields.iter().enumerate().skip(first);
        for ((at, field), row) in shown.zip(fields.rows()) {
            field.draw(frame, row, at == self.at);
        }
        let notes = Paragraph::new(notes).wrap(Wrap { trim: false });
        frame.render_widget(notes, below);
    }
}

/// What the tests of every screen share.
#[cfg(test)]
mod testing {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// A config as a login that worked leaves it.
    pub fn saved() -> Config {
        let mut config = Config::default();
        config.server.host = "news.example.com".to_owned();
        config.server.username = "reader".to_owned();
        config.server.password = "hunter2".to_owned();
        config
    }

    pub fn app(config: Config) -> App {
        App::new(config, None, PathBuf::from("/cache/staging"))
    }

    pub fn press(app: &mut App, code: KeyCode) -> Action {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    pub fn control(app: &mut App, letter: char) -> Action {
        app.on_key(KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL))
    }

    /// Types `text` over what the field holds.
    pub fn fill(app: &mut App, text: &str) {
        control(app, 'u');
        for letter in text.chars() {
            assert_eq!(press(app, KeyCode::Char(letter)), Action::None);
        }
    }

    /// The rows of a terminal of this size after `draw`.
    pub fn rows(width: u16, height: u16, draw: impl FnOnce(&mut Frame)) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(draw).unwrap();
        let cells = terminal.backend().buffer().content();
        cells
            .chunks(usize::from(width.max(1)))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    pub fn drawn(app: &App) -> String {
        rows(100, 30, |frame| app.draw(frame)).join("\n")
    }

    pub fn assert_shows(screen: &str, text: &str) {
        assert!(screen.contains(text), "{text:?} is not in\n{screen}");
    }

    /// The path of a folder with the names the disk has for them. Windows can
    /// hand out a temporary folder under a short name (`RUNNER~1`), and a typed
    /// folder is spelled out like any other name.
    pub fn on_disk(folder: &std::path::Path) -> PathBuf {
        let disk = std::fs::canonicalize(folder).unwrap();
        let text = disk.to_str().unwrap();
        // Windows answers `\\?\C:\...`.
        PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text))
    }

    pub fn assert_hides(screen: &str, text: &str) {
        assert!(!screen.contains(text), "{text:?} is in\n{screen}");
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn events() -> Vec<Event> {
        use crate::events::Stage;
        let path = PathBuf::from("/media/out/Movies/Movie B");
        vec![
            Event::Connections {
                connected: 7,
                of: 10,
            },
            Event::PostStarted {
                path: path.clone(),
                bytes: 10_000_000_000,
            },
            Event::Progress {
                stage: Stage::Recovery,
                done: 1,
                of: 3,
            },
            Event::Progress {
                stage: Stage::Uploading,
                done: 7412,
                of: 13702,
            },
            Event::PostDone {
                path: path.clone(),
                hash: "a3f9c0de11".to_owned(),
                bytes: 10_000_000_000,
            },
            Event::PostFailed {
                path: path.clone(),
                reason: "cannot be read".to_owned(),
            },
            Event::PostStarted { path, bytes: 1 },
            Event::Progress {
                stage: Stage::Packing,
                done: 1,
                of: 3,
            },
            Event::Connections {
                connected: 0,
                of: 10,
            },
            Event::Waiting {
                seconds: 32,
                reason: "timed out".to_owned(),
            },
        ]
    }

    /// An app on the run screen. The folder has to stay for as long as it
    /// takes to start.
    fn running() -> App {
        let dir = tempfile::tempdir().unwrap();
        let mut config = saved();
        config.folders.parent = dir.path().display().to_string();
        config.folders.destination = dir.path().join("nzb").display().to_string();
        config.folders.staging = dir.path().join("staging").display().to_string();
        let mut app = app(config);
        press(&mut app, KeyCode::Enter);
        app
    }

    #[test]
    fn a_saved_server_opens_on_folders() {
        let app = app(saved());
        assert_shows(&drawn(&app), "Parent folder");
        assert_eq!(app.config(), &saved());
        assert_eq!(app.summary(), None);
    }

    #[test]
    fn server_prefilled() {
        let mut config = saved();
        config.server.port = 8563;
        config.server.connections = 37;
        let mut app = app(config);
        assert_eq!(press(&mut app, KeyCode::F(2)), Action::None);
        let screen = drawn(&app);
        for text in ["news.example.com", "8563", "reader", "37", "•••••••"] {
            assert_shows(&screen, text);
        }
        assert_hides(&screen, "hunter2");
        assert_shows(&screen, "Enter saves   Esc goes back");
    }

    #[test]
    fn login_refused_opens_the_server_screen() {
        let mut app = app(saved());
        app.login_refused("Login refused: 481 Authentication failed".to_owned());
        let screen = drawn(&app);
        for text in ["news.example.com", "563", "reader", "10", "•••••••"] {
            assert_shows(&screen, text);
        }
        assert_hides(&screen, "hunter2");
        assert_shows(&screen, "Login refused: 481 Authentication failed");
        assert_shows(&screen, "Enter saves   Esc quits");
        assert_eq!(press(&mut app, KeyCode::Esc), Action::Quit);
    }

    #[test]
    fn events_reach_the_run_screen() {
        let mut app = running();
        let now = Instant::now();
        assert_shows(&drawn(&app), "0 of 10 connections");
        for event in events() {
            app.on_event(event, now);
        }
        assert_shows(&drawn(&app), "next try in 32 s");
        app.on_tick(now + std::time::Duration::from_secs(2));
        assert_shows(&drawn(&app), "next try in 30 s");
        let (connected, of) = (7, 10);
        app.on_event(Event::Connections { connected, of }, now);
        let screen = drawn(&app);
        assert_shows(&screen, "news.example.com, 7 of 10 connections");
        assert_hides(&screen, "next try");

        let summary = Summary {
            uploaded: 1,
            ..Summary::default()
        };
        app.on_event(Event::Finished(summary.clone()), now);
        assert_eq!(app.summary(), Some(&summary));
    }

    #[test]
    fn events_before_the_run_are_ignored() {
        let mut app = app(saved());
        let now = Instant::now();
        app.on_event(Event::Finished(Summary::default()), now);
        app.on_tick(now);
        assert_eq!(app.summary(), None);
        assert_shows(&drawn(&app), "Parent folder");
    }

    #[test]
    fn only_a_press_counts() {
        let mut app = app(saved());
        for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
            let key = KeyEvent::new_with_kind(KeyCode::Esc, KeyModifiers::NONE, kind);
            assert_eq!(app.on_key(key), Action::None);
        }
        assert_eq!(press(&mut app, KeyCode::Esc), Action::Quit);
    }

    #[test]
    fn ctrl_c() {
        assert_eq!(control(&mut app(Config::default()), 'c'), Action::Quit);
        assert_eq!(control(&mut app(saved()), 'c'), Action::Quit);
        let mut running = running();
        assert_eq!(control(&mut running, 'c'), Action::Stop);
        assert_eq!(control(&mut running, 'c'), Action::None);
    }

    #[test]
    fn a_c_is_a_letter() {
        let mut app = app(Config::default());
        assert_eq!(press(&mut app, KeyCode::Char('c')), Action::None);
        assert_shows(&drawn(&app), "Host            c ");
    }

    #[test]
    fn only_q_stops_a_run() {
        let mut app = running();
        assert_eq!(press(&mut app, KeyCode::Esc), Action::None);
        assert_eq!(press(&mut app, KeyCode::Char('x')), Action::None);
        assert_eq!(press(&mut app, KeyCode::Char('q')), Action::Stop);
        assert_eq!(press(&mut app, KeyCode::Char('q')), Action::None);
        assert_shows(&drawn(&app), "Stopping");
    }

    #[test]
    fn tiny_terminal() {
        let mut refused = app(saved());
        refused.login_refused("Login refused: 481 Authentication failed".to_owned());
        let mut missing = app(saved());
        press(&mut missing, KeyCode::Enter);
        let mut busy = running();
        for event in events() {
            busy.on_event(event, Instant::now());
        }
        let apps = [app(Config::default()), refused, missing, running(), busy];
        let sizes = [(10, 3), (1, 1), (0, 0), (3, 40), (200, 2), (200, 60)];
        for app in &apps {
            for (width, height) in sizes {
                let rows = rows(width, height, |frame| app.draw(frame));
                assert_eq!(rows.len(), usize::from(height));
            }
            // One terminal that changes its size between two draws.
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            for (width, height) in sizes {
                terminal.backend_mut().resize(width, height);
                terminal.draw(|frame| app.draw(frame)).unwrap();
            }
            assert_shows(&drawn(app), "┌");
        }
    }

    #[test]
    fn nothing_is_drawn_outside_the_frame() {
        let mut busy = running();
        for event in events() {
            busy.on_event(event, Instant::now());
        }
        let mut missing = app(saved());
        press(&mut missing, KeyCode::Enter);
        for app in [app(Config::default()), missing, busy] {
            for height in 2..30 {
                for width in [2, 3, 10, 40, 80] {
                    let rows = rows(width, height, |frame| app.draw(frame));
                    let line = "─".repeat(usize::from(width) - 2);
                    assert_eq!(rows.last(), Some(&format!("└{line}┘")));
                    for row in &rows[1..rows.len() - 1] {
                        assert!(row.starts_with('│'), "{row}");
                        assert!(row.ends_with('│'), "{row}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_short_terminal_shows_the_field_with_the_cursor() {
        let mut app = app(Config::default());
        press(&mut app, KeyCode::Up);
        let screen = rows(60, 8, |frame| app.draw(frame)).join("\n");
        assert_shows(&screen, "Proxy password");
        assert_shows(&screen, "Enter saves   Esc quits");
        assert_hides(&screen, "Host");
    }

    #[test]
    fn a_long_value_shows_the_part_with_the_cursor() {
        let mut app = app(Config::default());
        fill(&mut app, &format!("{}.example.com", "x".repeat(200)));
        assert_shows(&drawn(&app), "xxx.example.com ");
        press(&mut app, KeyCode::Home);
        assert_hides(&drawn(&app), "example");
    }

    #[test]
    fn the_cursor_is_where_a_letter_goes() {
        let mut app = app(Config::default());
        fill(&mut app, "abc");
        press(&mut app, KeyCode::Left);
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        // The border, a space, 16 columns of label, two letters.
        terminal.backend_mut().assert_cursor_position((20, 1));
    }
}
