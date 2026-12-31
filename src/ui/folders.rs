//! The folders screen: what is uploaded, where the NZB files go and where
//! the archives are written meanwhile.

use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::text::Line;
use ratatui::widgets::Block;
use tui_input::Input;

use super::{Field, Form, panel, path, problem};
use crate::config::{self, Config};
use crate::dirs;

const LABELS: [&str; 3] = ["Parent folder", "NZB folder", "Staging folder"];

pub struct Folders {
    form: Form<3>,
    problem: Option<String>,
}

impl Folders {
    pub fn new(saved: &config::Folders, default_staging: &Path) -> Folders {
        let staging = if saved.staging.is_empty() {
            &default_staging.display().to_string()
        } else {
            &saved.staging
        };
        let field = |label, folder| Field::new(label, path::as_typed(folder, dirs::UNESCAPE));
        let [parent_label, destination_label, staging_label] = LABELS;
        Folders {
            form: Form::new([
                field(parent_label, &saved.parent),
                field(destination_label, &saved.destination),
                field(staging_label, staging),
            ]),
            problem: None,
        }
    }

    pub fn on_key(&mut self, key: KeyEvent, home: Option<&Path>) {
        if key.code == KeyCode::Tab
            && let Some(completed) = path::complete(self.form.input().value(), home)
        {
            *self.form.input() = Input::new(completed);
        } else {
            self.form.on_key(key);
        }
    }

    /// The three folders, there and in their one spelling, and `config` with
    /// them. None when that cannot be, and the screen says why.
    pub fn prepare(
        &mut self,
        config: &Config,
        home: Option<&Path>,
    ) -> Option<(Config, [PathBuf; 3])> {
        let typed = self
            .form
            .values()
            .map(|value| path::absolute(path::clean(value, home, dirs::UNESCAPE)));
        let prepared = prepared(config, typed);
        self.problem = prepared.as_ref().err().cloned();
        prepared.ok()
    }

    pub fn draw(&self, frame: &mut Frame) {
        let area = panel(frame, Block::bordered().title(" Folders "));
        let mut notes = vec![Line::default()];
        notes.extend(self.problem.as_deref().map(problem));
        notes.push(Line::from(
            "Enter uploads (posted articles cannot be removed)",
        ));
        notes.push(Line::from("Tab completes   F2 server   Esc quits"));
        self.form.draw(frame, area, notes);
    }
}

fn prepared(config: &Config, folders: [PathBuf; 3]) -> Result<(Config, [PathBuf; 3]), String> {
    for (folder, label) in folders.iter().zip(LABELS) {
        if folder.as_os_str().is_empty() {
            return Err(format!("{label} not set"));
        }
    }
    // Before anything is created. The one spelling differs in dots, case or
    // the form of an accent, so what passes here passes in it too.
    let checked = holding(config, &folders).check();
    checked.map_err(|error| error.to_string())?;
    let [parent, destination, staging] = &folders;
    if !parent.is_dir() {
        return Err(format!("Parent folder not found: {}", parent.display()));
    }
    // A link to the parent folder is the parent folder.
    let leads_to = |folder: &Path| dirs::resolved(&path::normal(folder));
    let of_parent = leads_to(parent);
    for (folder, label) in folders.iter().zip(LABELS).skip(1) {
        if leads_to(folder) == of_parent {
            return Err(format!("{label} is the parent folder"));
        }
    }
    let cannot = |folder: &Path, error| format!("Cannot create {}: {error}", folder.display());
    dirs::create_private(destination).map_err(|error| cannot(destination, error))?;
    dirs::create_private(staging).map_err(|error| cannot(staging, error))?;
    let folders = folders.map(|folder| path::normal(&folder));
    Ok((holding(config, &folders), folders))
}

fn holding(config: &Config, folders: &[PathBuf; 3]) -> Config {
    let [parent, destination, staging] = folders
        .each_ref()
        .map(|folder| folder.display().to_string());
    Config {
        folders: config::Folders {
            parent,
            destination,
            staging,
        },
        ..config.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::super::*;
    use std::path::{MAIN_SEPARATOR, Path};

    fn text(path: &Path) -> String {
        path.display().to_string()
    }

    /// An app whose folders are `out`, `nzb` and `staging` below `dir`. Only
    /// `out` exists.
    fn app_in(dir: &Path) -> App {
        std::fs::create_dir(dir.join("out")).unwrap();
        let mut config = saved();
        config.folders.parent = text(&dir.join("out"));
        config.folders.destination = text(&dir.join("nzb"));
        config.folders.staging = text(&dir.join("staging"));
        app(config)
    }

    #[test]
    fn filled_from_the_config() {
        let mut config = saved();
        config.folders.parent = "/media/out".to_owned();
        config.folders.destination = "/media/nzb".to_owned();
        let screen = drawn(&app(config.clone()));
        for text in [
            "Folders",
            "Parent folder   /media/out",
            "NZB folder      /media/nzb",
            "Staging folder  /cache/staging",
            "Enter uploads (posted articles cannot be removed)",
            "Tab completes   F2 server   Esc quits",
        ] {
            assert_shows(&screen, text);
        }
        config.folders.staging = "/fast/staging".to_owned();
        assert_shows(&drawn(&app(config)), "Staging folder  /fast/staging");
    }

    #[test]
    fn tab_completes_then_moves() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("Movies")).unwrap();
        let mut app = App::new(
            saved(),
            Some(dir.path().to_owned()),
            PathBuf::from("/cache/staging"),
        );
        fill(&mut app, "~/Mo");
        press(&mut app, KeyCode::Tab);
        let completed = format!("Parent folder   ~/Movies{MAIN_SEPARATOR} ");
        assert_shows(&drawn(&app), &completed);
        press(&mut app, KeyCode::Tab);
        fill(&mut app, "x");
        assert_shows(&drawn(&app), &completed);
        assert_shows(&drawn(&app), "NZB folder      x");
    }

    #[test]
    fn a_missing_parent_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_in(dir.path());
        let missing = dir.path().join("missing");
        fill(&mut app, &text(&missing));
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        // Wide enough for any temporary folder.
        let screen = rows(300, 20, |frame| app.draw(frame)).join("\n");
        assert_shows(
            &screen,
            &format!("Parent folder not found: {}", text(&missing)),
        );
        assert!(!dir.path().join("nzb").exists());
    }

    #[test]
    fn a_parent_that_is_a_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_in(dir.path());
        std::fs::write(dir.path().join("file"), "").unwrap();
        fill(&mut app, &text(&dir.path().join("file")));
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert_shows(&drawn(&app), "Parent folder not found:");
    }

    /// However it is typed. Nothing is created or kept.
    /// A link to the parent folder leads to the parent folder.
    #[cfg(unix)]
    #[test]
    fn a_link_to_the_parent_folder_is_refused_as_another_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_in(dir.path());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("out"), &link).unwrap();
        press(&mut app, KeyCode::Down);
        fill(&mut app, &text(&link));
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert_shows(&drawn(&app), "NZB folder is the parent folder");
    }

    #[test]
    fn the_parent_folder_is_refused_as_another_one() {
        let dir = tempfile::tempdir().unwrap();
        for (label, steps) in [("NZB folder", 1), ("Staging folder", 2)] {
            for typed in ["out", "out/../out"] {
                let sub = tempfile::tempdir_in(dir.path()).unwrap();
                let mut app = app_in(sub.path());
                let before = app.config().clone();
                for _ in 0..steps {
                    press(&mut app, KeyCode::Down);
                }
                fill(&mut app, &text(&sub.path().join(typed)));
                assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
                assert_shows(&drawn(&app), &format!("{label} is the parent folder"));
                assert_eq!(app.config(), &before);
                assert_eq!(std::fs::read_dir(sub.path()).unwrap().count(), 1);
            }
        }
    }

    #[test]
    fn enter_creates_the_other_two_and_starts() {
        let dir = tempfile::tempdir().unwrap();
        let root = on_disk(dir.path());
        let mut app = app_in(&root);
        // What a pasted path and a completed one look like.
        let out = root.join("out");
        fill(&mut app, &format!(" '{}{MAIN_SEPARATOR}' ", text(&out)));
        let destination = root.join("deep").join("nzb");
        press(&mut app, KeyCode::Down);
        fill(&mut app, &text(&destination));
        let staging = root.join("staging");

        let action = press(&mut app, KeyCode::Enter);

        let mut config = saved();
        config.folders.parent = text(&out);
        config.folders.destination = text(&destination);
        config.folders.staging = text(&staging);
        assert!(destination.is_dir());
        assert!(staging.is_dir());
        #[cfg(unix)]
        for new in [&destination, &root.join("deep"), &staging] {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(new).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", new.display());
        }
        assert_eq!(app.config(), &config);
        let start = Action::Start {
            config,
            parent: out.clone(),
            destination,
            staging,
        };
        assert_eq!(action, start);
        assert_shows(&drawn(&app), "q stops");
    }

    #[test]
    fn a_relative_folder_is_made_absolute() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_in(dir.path());
        // Tests run in the folder that holds Cargo.toml.
        fill(&mut app, "src");
        press(&mut app, KeyCode::Enter);
        let expected = std::env::current_dir().unwrap().join("src");
        assert_eq!(app.config().folders.parent, text(&expected));
    }

    #[test]
    fn dots_leave_the_screen_folded() {
        let dir = tempfile::tempdir().unwrap();
        let root = on_disk(dir.path());
        let mut app = app_in(&root);
        for name in ["out", "nzb", "staging"] {
            fill(&mut app, &text(&root.join("out/..").join(name)));
            press(&mut app, KeyCode::Down);
        }
        let action = press(&mut app, KeyCode::Enter);
        let [parent, destination, staging] = ["out", "nzb", "staging"].map(|name| root.join(name));
        let folders = &app.config().folders;
        assert_eq!(folders.parent, text(&parent));
        assert_eq!(folders.destination, text(&destination));
        assert_eq!(folders.staging, text(&staging));
        let start = Action::Start {
            config: app.config().clone(),
            parent,
            destination,
            staging,
        };
        assert_eq!(action, start);
    }

    #[cfg(unix)]
    #[test]
    fn the_staging_folder_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_in(dir.path());
        press(&mut app, KeyCode::Enter);
        let staging = std::fs::metadata(dir.path().join("staging")).unwrap();
        assert_eq!(staging.permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn a_control_character_is_refused_before_anything_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_in(dir.path());
        press(&mut app, KeyCode::Down);
        let folder = text(&dir.path().join("a\u{7}b"));
        fill(&mut app, &folder);

        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);

        let mut config = app.config().clone();
        config.folders.destination = folder;
        let message = config.check().unwrap_err().to_string();
        assert_shows(&drawn(&app), &message);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_saved_folder_that_ends_in_a_space_is_found() {
        let mut config = saved();
        config.folders.parent = "/media/Name ".to_owned();
        assert_shows(&drawn(&app(config)), "Parent folder   '/media/Name '");
    }

    #[test]
    fn an_empty_field_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_in(dir.path());
        for label in ["Parent folder", "NZB folder", "Staging folder"] {
            let before = app.config().folders.clone();
            control(&mut app, 'u');
            assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
            assert_shows(&drawn(&app), &format!("{label} not set"));
            assert!(!dir.path().join("nzb").exists());
            assert_eq!(app.config().folders, before);
            fill(&mut app, &text(&dir.path().join("out")));
            press(&mut app, KeyCode::Down);
        }
    }

    #[test]
    fn a_folder_that_cannot_be_created_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_in(dir.path());
        std::fs::write(dir.path().join("file"), "").unwrap();
        press(&mut app, KeyCode::Down);
        let below = text(&dir.path().join("file").join("nzb"));
        fill(&mut app, &below);
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        let screen = rows(300, 20, |frame| app.draw(frame)).join("\n");
        assert_shows(&screen, &format!("Cannot create {below}: "));
    }

    #[test]
    fn a_staging_folder_that_cannot_be_created_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_in(dir.path());
        std::fs::write(dir.path().join("staging"), "").unwrap();
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert_shows(&drawn(&app), "Cannot create ");
    }

    #[test]
    fn what_was_typed_is_there_after_the_server_screen() {
        let mut app = app(saved());
        fill(&mut app, "/media/other");
        press(&mut app, KeyCode::F(2));
        assert_shows(&drawn(&app), "News server");
        press(&mut app, KeyCode::Esc);
        assert_shows(&drawn(&app), "/media/other");
        assert_eq!(press(&mut app, KeyCode::Esc), Action::Quit);
    }
}
