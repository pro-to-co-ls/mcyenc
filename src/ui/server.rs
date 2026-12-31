//! The server screen: the login, checked against the server before it is
//! saved.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::text::Line;
use ratatui::widgets::Block;

use super::{Action, Field, Form, panel, problem};
use crate::config::{self, Config};

enum Status {
    Editing,
    /// The login with this config is running.
    Checking(Box<Config>),
    Problem(String),
}

pub struct Server {
    form: Form<10>,
    /// What the config holds beside the fields of this screen.
    base: Config,
    status: Status,
    is_over_folders: bool,
}

impl Server {
    /// `is_over_folders`: Esc goes back to the folders screen.
    pub fn new(config: &Config, is_over_folders: bool) -> Server {
        let (server, proxy) = (&config.server, &config.proxy);
        let fields = [
            Field::new("Host", &server.host),
            Field::new("Port", server.port.to_string()),
            Field::new("Username", &server.username),
            Field::secret("Password", &server.password),
            Field::new("Connections", server.connections.to_string()),
            Field::new("Newsgroups", config.post.groups.join(", ")),
            Field::new("Proxy host", &proxy.host),
            Field::new("Proxy port", proxy.port.to_string()),
            Field::new("Proxy username", &proxy.username),
            Field::secret("Proxy password", &proxy.password),
        ];
        Server {
            form: Form::new(fields),
            base: config.clone(),
            status: Status::Editing,
            is_over_folders,
        }
    }

    pub fn is_over_folders(&self) -> bool {
        self.is_over_folders
    }

    /// `line` says why the login did not work.
    pub fn refuse(&mut self, line: String) {
        self.status = Status::Problem(line);
    }

    /// While a login is checked the form is locked: what is typed then would
    /// not be what was checked.
    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        if matches!(self.status, Status::Checking(_)) {
            return Action::None;
        }
        if key.code != KeyCode::Enter {
            self.form.on_key(key);
            return Action::None;
        }
        match self.typed() {
            Ok(config) => {
                self.status = Status::Checking(Box::new(config.clone()));
                Action::Login(config)
            }
            Err(message) => {
                self.status = Status::Problem(message);
                Action::None
            }
        }
    }

    /// The config that logged in, when this is the answer to a login the
    /// screen waits for and it worked.
    pub fn on_login(&mut self, result: Result<(), String>) -> Option<Config> {
        let Status::Checking(config) = &self.status else {
            return None;
        };
        match result {
            Ok(()) => Some(Config::clone(config)),
            Err(reason) => {
                self.refuse(reason);
                None
            }
        }
    }

    /// The config with what is in the fields. The passwords are taken as they
    /// are, the rest without the spaces around it.
    fn typed(&self) -> Result<Config, String> {
        let [
            host,
            port,
            username,
            password,
            connections,
            groups,
            proxy_host,
            proxy_port,
            proxy_username,
            proxy_password,
        ] = self.form.values();
        let mut config = self.base.clone();
        config.server = config::Server {
            host: host.trim().to_owned(),
            port: number("Port", port, 65535)?,
            username: username.trim().to_owned(),
            password: password.to_owned(),
            connections: number("Connections", connections, 100)?,
        };
        config.post.groups = groups
            .split(',')
            .map(|group| group.trim().to_owned())
            .filter(|group| !group.is_empty())
            .collect();
        config.proxy = config::Proxy {
            host: proxy_host.trim().to_owned(),
            port: number("Proxy port", proxy_port, 65535)?,
            username: proxy_username.trim().to_owned(),
            password: proxy_password.to_owned(),
        };
        config.check().map_err(|error| error.to_string())?;
        if config.has_server() {
            Ok(config)
        } else {
            Err("Host, username and password must be set".to_owned())
        }
    }

    pub fn draw(&self, frame: &mut Frame) {
        let area = panel(frame, Block::bordered().title(" News server "));
        let mut notes = vec![Line::default()];
        match &self.status {
            Status::Editing => {}
            Status::Checking(_) => notes.push(Line::from("Checking login")),
            Status::Problem(text) => notes.push(problem(text)),
        }
        notes.push(Line::from(if self.is_over_folders {
            "Enter saves   Esc goes back"
        } else {
            "Enter saves   Esc quits"
        }));
        self.form.draw(frame, area, notes);
    }
}

/// What does not fit a setting's type cannot be handed to `Config::check`.
fn number(label: &str, text: &str, max: u16) -> Result<u16, String> {
    text.trim()
        .parse()
        .map_err(|_| format!("{label} must be 1 to {max}"))
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::super::*;

    /// The fields from the top, with a text for each.
    const TYPED: [&str; 10] = [
        "news.example.org",
        "8563",
        "someone",
        " pass word ",
        "25",
        "alt.binaries.test, alt.binaries.misc,",
        "127.0.0.1",
        "9050",
        "tor",
        "onion",
    ];

    fn typed_in() -> App {
        let mut app = app(Config::default());
        for text in TYPED {
            fill(&mut app, text);
            press(&mut app, KeyCode::Tab);
        }
        app
    }

    fn expected() -> Config {
        let mut config = Config::default();
        config.server.host = "news.example.org".to_owned();
        config.server.port = 8563;
        config.server.username = "someone".to_owned();
        config.server.password = " pass word ".to_owned();
        config.server.connections = 25;
        config.post.groups = vec![
            "alt.binaries.test".to_owned(),
            "alt.binaries.misc".to_owned(),
        ];
        config.proxy.host = "127.0.0.1".to_owned();
        config.proxy.port = 9050;
        config.proxy.username = "tor".to_owned();
        config.proxy.password = "onion".to_owned();
        config
    }

    #[test]
    fn opens_without_a_server() {
        let screen = drawn(&app(Config::default()));
        for text in [
            "News server",
            "Host",
            "Port            563",
            "Username",
            "Password",
            "Connections     10",
            "Newsgroups      alt.binaries.misc",
            "Proxy host",
            "Proxy port      1080",
            "Proxy username",
            "Proxy password",
            "Enter saves   Esc quits",
        ] {
            assert_shows(&screen, text);
        }
    }

    #[test]
    fn typing_fills_the_fields() {
        let screen = drawn(&typed_in());
        for text in [
            "Host            news.example.org",
            "Port            8563",
            "Username        someone",
            "Password        •••••••••••",
            "Connections     25",
            "Newsgroups      alt.binaries.test, alt.binaries.misc,",
            "Proxy host      127.0.0.1",
            "Proxy port      9050",
            "Proxy username  tor",
            "Proxy password  •••••",
        ] {
            assert_shows(&screen, text);
        }
        assert_hides(&screen, "pass word");
        assert_hides(&screen, "onion");
    }

    #[test]
    fn keys_move_between_the_fields() {
        let mut app = app(Config::default());
        // Down, Tab, Up, Shift-Tab and around both ends.
        let steps = [
            (KeyCode::Down, "Port            5630"),
            (KeyCode::Tab, "Username        0"),
            (KeyCode::Up, "Port            56300"),
            (KeyCode::BackTab, "Host            0"),
            (KeyCode::Up, "Proxy password  •"),
            (KeyCode::Down, "Host            00"),
        ];
        for (key, text) in steps {
            press(&mut app, key);
            press(&mut app, KeyCode::Char('0'));
            assert_shows(&drawn(&app), text);
        }
    }

    #[test]
    fn an_empty_host_shows_what_the_check_says() {
        let mut config = Config::default();
        config.server.username = "someone".to_owned();
        let message = config.check().unwrap_err().to_string();
        let mut app = app(config);
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert_shows(&drawn(&app), &message);
    }

    #[test]
    fn a_login_needs_host_username_and_password() {
        let mut app = app(Config::default());
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert_shows(&drawn(&app), "Host, username and password must be set");
    }

    #[test]
    fn numbers_out_of_range_are_refused() {
        let cases = [
            (1, "x", "Port must be 1 to 65535"),
            (4, "", "Connections must be 1 to 100"),
            (7, "65536", "Proxy port must be 1 to 65535"),
        ];
        for (field, text, message) in cases {
            let mut app = app(saved());
            press(&mut app, KeyCode::F(2));
            for _ in 0..field {
                press(&mut app, KeyCode::Down);
            }
            fill(&mut app, text);
            assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
            assert_shows(&drawn(&app), message);
        }
    }

    #[test]
    fn enter_logs_in_with_what_was_typed() {
        let mut app = typed_in();
        assert_eq!(press(&mut app, KeyCode::Enter), Action::Login(expected()));
        assert_shows(&drawn(&app), "Checking login");
        assert_eq!(app.config(), &Config::default());
    }

    #[test]
    fn a_form_is_locked_while_its_login_is_checked() {
        let mut app = typed_in();
        press(&mut app, KeyCode::Enter);
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        press(&mut app, KeyCode::Char('x'));
        assert_hides(&drawn(&app), "news.example.orgx");
        assert_eq!(press(&mut app, KeyCode::Esc), Action::Quit);
    }

    #[test]
    fn a_refused_login_is_shown() {
        let mut app = typed_in();
        press(&mut app, KeyCode::Enter);
        let refusal = Err("Login refused: 481 Authentication failed".to_owned());
        assert_eq!(app.on_login(refusal), Action::None);
        let screen = drawn(&app);
        assert_shows(&screen, "Login refused: 481 Authentication failed");
        assert_shows(&screen, "news.example.org");
        assert_hides(&screen, "Checking login");
        assert_eq!(app.config(), &Config::default());
        assert_eq!(press(&mut app, KeyCode::Enter), Action::Login(expected()));
    }

    /// Nobody refused it.
    #[test]
    fn a_login_without_an_answer_is_shown() {
        let mut app = typed_in();
        press(&mut app, KeyCode::Enter);
        let error = "news.example.org: no answer from the server";
        assert_eq!(app.on_login(Err(error.to_owned())), Action::None);
        let screen = drawn(&app);
        assert_shows(&screen, error);
        assert_hides(&screen, "refused");
    }

    #[test]
    fn a_login_that_worked_moves_to_folders() {
        let mut app = typed_in();
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.on_login(Ok(())), Action::None);
        assert_shows(&drawn(&app), "Parent folder");
        assert_eq!(app.config(), &expected());
    }

    #[test]
    fn a_login_nobody_waits_for_changes_nothing() {
        let mut app = app(saved());
        press(&mut app, KeyCode::F(2));
        fill(&mut app, "other.example.com");
        press(&mut app, KeyCode::Enter);
        assert_eq!(press(&mut app, KeyCode::Esc), Action::None);
        assert_eq!(app.on_login(Ok(())), Action::None);
        assert_shows(&drawn(&app), "Parent folder");
        assert_eq!(app.config(), &saved());

        press(&mut app, KeyCode::F(2));
        assert_eq!(app.on_login(Err("timed out".to_owned())), Action::None);
        assert_hides(&drawn(&app), "timed out");
        assert_eq!(app.on_login(Ok(())), Action::None);
        assert_shows(&drawn(&app), "News server");
    }
}
