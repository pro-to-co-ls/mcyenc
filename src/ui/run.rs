//! The run screen: what is being uploaded, how fast, and what is finished.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Text};
use ratatui::widgets::Block;

use super::{Action, columns_of, panel, problem};
use crate::events::{Event, Stage, Summary};
use crate::types::{grouped, size};

/// The stages in the order their bars are drawn.
const STAGES: [(Stage, &str); 4] = [
    (Stage::Packing, "Packing"),
    (Stage::Uploading, "Uploading"),
    (Stage::Recovery, "Recovery"),
    (Stage::Checking, "Checking"),
];

/// The columns of a bar where the terminal is wide enough.
const BAR_WIDTH: u16 = 28;

struct Progress {
    stage: Stage,
    done: u64,
    of: u64,
}

struct Waiting {
    since: Instant,
    seconds: u64,
    left: u64,
    reason: String,
}

pub struct Run {
    host: String,
    parent: PathBuf,
    connected: u16,
    of: u16,
    uploaded: u64,
    already: u64,
    failed: u64,
    /// The folder of the current post and its size.
    current: Option<(PathBuf, u64)>,
    /// The stages of the current post, the one that reported last at the end.
    progress: Vec<Progress>,
    waiting: Option<Waiting>,
    sent: Sent,
    /// The posts this run finished, oldest first.
    finished: Vec<Line<'static>>,
    is_stopping: bool,
    summary: Option<Summary>,
}

impl Run {
    pub fn new(host: String, connections: u16, parent: PathBuf) -> Run {
        Run {
            host,
            parent,
            connected: 0,
            of: connections,
            uploaded: 0,
            already: 0,
            failed: 0,
            current: None,
            progress: Vec::new(),
            waiting: None,
            sent: Sent::default(),
            finished: Vec::new(),
            is_stopping: false,
            summary: None,
        }
    }

    /// Asked for once: a run that is stopping needs no second word.
    pub fn stop(&mut self) -> Action {
        if self.is_stopping {
            return Action::None;
        }
        self.is_stopping = true;
        Action::Stop
    }

    pub fn summary(&self) -> Option<&Summary> {
        self.summary.as_ref()
    }

    pub fn on_tick(&mut self, now: Instant) {
        self.sent.forget_old(now);
        if let Some(waiting) = &mut self.waiting {
            let waited = now.saturating_duration_since(waiting.since);
            waiting.left = waiting.seconds.saturating_sub(waited.as_secs());
        }
    }

    pub fn on_event(&mut self, event: Event, now: Instant) {
        self.on_tick(now);
        match event {
            Event::Connections { connected, of } => {
                if connected > 0 {
                    self.waiting = None;
                }
                (self.connected, self.of) = (connected, of);
            }
            Event::Waiting { seconds, reason } => {
                self.waiting = Some(Waiting {
                    since: now,
                    seconds,
                    left: seconds,
                    reason,
                });
            }
            Event::Skipped => self.already += 1,
            Event::PostStarted { path, bytes } => {
                self.progress.clear();
                self.current = Some((path, bytes));
            }
            Event::Progress { stage, done, of } => {
                self.progress.retain(|known| known.stage != stage);
                self.progress.push(Progress { stage, done, of });
            }
            Event::Sent { bytes } => self.sent.add(now, bytes),
            Event::PostDone { path, hash, bytes } => {
                self.uploaded += 1;
                let hash: String = hash.chars().take(8).collect();
                let path = self.below_parent(&path);
                let text = format!("  uploaded  {hash}...  {}  {path}", size(bytes));
                self.finish(Line::from(text));
            }
            Event::PostFailed { path, reason } => {
                self.failed += 1;
                let path = self.below_parent(&path);
                let text = format!("  failed  {path}  {reason}");
                self.finish(Line::styled(text, Style::new().fg(Color::Red)));
            }
            Event::Finished(summary) => self.summary = Some(summary),
        }
    }

    fn finish(&mut self, line: Line<'static>) {
        self.current = None;
        self.progress.clear();
        self.finished.push(line);
    }

    /// The path below the parent folder. A post continued from an earlier run
    /// can be anywhere, and the parent can be a post itself: those have their
    /// full path.
    fn below_parent(&self, path: &Path) -> String {
        path.strip_prefix(&self.parent)
            .ok()
            .filter(|below| !below.as_os_str().is_empty())
            .unwrap_or(path)
            .display()
            .to_string()
    }

    pub fn draw(&self, frame: &mut Frame) {
        let header = format!(
            " {}, {} of {} connections ",
            self.host, self.connected, self.of
        );
        let block = Block::bordered()
            .title(" mcyenc ")
            .title(Line::from(header).right_aligned());
        let area = panel(frame, block);

        let waiting = self.waiting_lines();
        let stages = self.stage_lines();
        // The first to go where the rows do not suffice.
        let blank = Constraint::Max(1);
        let rows = [
            Constraint::Length(1),
            Constraint::Length(1),
            blank,
            Constraint::Length(columns_of(waiting.len())),
            Constraint::Max(columns_of(waiting.len().min(1))),
            Constraint::Length(1),
            Constraint::Length(columns_of(stages.len())),
            blank,
            Constraint::Fill(1),
            blank,
            Constraint::Length(1),
        ];
        let [
            parent,
            counters,
            _,
            waiting_area,
            _,
            current,
            stage_area,
            _,
            finished,
            _,
            footer,
        ] = Layout::vertical(rows).areas(area);

        draw_path(frame, &self.parent, parent);
        frame.render_widget(Line::from(self.counters()), counters);
        frame.render_widget(Text::from(waiting), waiting_area);
        if let Some((path, bytes)) = &self.current {
            let bytes = Line::from(size(*bytes));
            let columns = [
                Constraint::Fill(1),
                Constraint::Length(columns_of(bytes.width())),
            ];
            let [path_area, bytes_area] = Layout::horizontal(columns).spacing(3).areas(current);
            draw_path(frame, path, path_area);
            frame.render_widget(bytes, bytes_area);
        }
        draw_stages(frame, &stages, stage_area);
        for (line, row) in self.finished.iter().rev().zip(finished.rows()) {
            frame.render_widget(line, row);
        }
        let keys = if self.is_stopping {
            "Stopping"
        } else {
            "q stops (the upload continues on the next start)"
        };
        frame.render_widget(Line::from(keys), footer);
    }

    fn counters(&self) -> String {
        format!(
            "{} uploaded   {} already uploaded   {} failed   {}/s",
            grouped(self.uploaded),
            grouped(self.already),
            grouped(self.failed),
            size(self.sent.bytes_per_second() as u64)
        )
    }

    /// A server that has a connection up is answering, whatever the others
    /// wait for: the header says how many there are.
    fn waiting_lines(&self) -> Vec<Line<'_>> {
        match &self.waiting {
            Some(waiting) if self.connected == 0 => vec![
                Line::from(format!(
                    "Server not answering, next try in {} s",
                    waiting.left
                )),
                problem(&waiting.reason),
            ],
            _ => Vec::new(),
        }
    }

    /// The stages that are not finished, and the one that reported last: name,
    /// percent, and what is behind the bar.
    fn stage_lines(&self) -> Vec<(&'static str, usize, String)> {
        let last = self.progress.last().map(|progress| progress.stage);
        let mut lines = Vec::new();
        for (stage, name) in STAGES {
            let known = self.progress.iter().find(|known| known.stage == stage);
            let shown = known.filter(|known| known.done < known.of || last == Some(stage));
            lines.extend(shown.map(|progress| {
                let percent = percent(progress.done, progress.of);
                (name, percent, self.behind_the_bar(progress, percent))
            }));
        }
        lines
    }

    fn behind_the_bar(&self, progress: &Progress, percent: usize) -> String {
        let mut text = format!("{percent:>4}%");
        if matches!(progress.stage, Stage::Uploading | Stage::Checking) {
            let (done, of) = (grouped(progress.done), grouped(progress.of));
            text.push_str(&format!("   {done} of {of} articles"));
        }
        let left = progress.of.saturating_sub(progress.done) as f64;
        let rate = self.sent.articles_per_second();
        if progress.stage == Stage::Uploading && left > 0.0 && rate > 0.0 {
            let seconds = (left / rate).ceil() as u64;
            text.push_str(&format!("   {} left", duration(seconds)));
        }
        text
    }
}

/// The articles of the last 10 seconds.
#[derive(Default)]
struct Sent {
    articles: VecDeque<(Instant, u64)>,
    /// From the oldest of them to now.
    span: Duration,
}

impl Sent {
    const WINDOW: Duration = Duration::from_secs(10);

    fn add(&mut self, now: Instant, bytes: u64) {
        self.articles.push_back((now, bytes));
    }

    fn forget_old(&mut self, now: Instant) {
        let age = |at: Instant| now.saturating_duration_since(at);
        self.articles.retain(|(at, _)| age(*at) <= Self::WINDOW);
        self.span = self
            .articles
            .front()
            .map_or(Duration::ZERO, |(at, _)| age(*at));
    }

    fn bytes_per_second(&self) -> f64 {
        self.per_second(|bytes| bytes as f64)
    }

    fn articles_per_second(&self) -> f64 {
        self.per_second(|_| 1.0)
    }

    /// The oldest article only starts the clock: the time it took itself is
    /// not known. 0 while there is nothing to measure.
    fn per_second(&self, weight: fn(u64) -> f64) -> f64 {
        if self.span.is_zero() {
            return 0.0;
        }
        let weights = self
            .articles
            .iter()
            .skip(1)
            .map(|(_, bytes)| weight(*bytes));
        weights.sum::<f64>() / self.span.as_secs_f64()
    }
}

/// The end of a path says more than its start: that is what stays where the
/// area is too narrow.
fn draw_path(frame: &mut Frame, path: &Path, area: Rect) {
    let mut line = Line::from(path.display().to_string());
    if line.width() > usize::from(area.width) {
        line = line.right_aligned();
    }
    frame.render_widget(line, area);
}

/// Three columns: the names, the bars, and what is behind them. The bars give
/// way on a narrow terminal.
fn draw_stages(frame: &mut Frame, stages: &[(&str, usize, String)], area: Rect) {
    let widest = stages.iter().map(|(_, _, text)| text.len()).max();
    let columns = [
        Constraint::Length(13),
        Constraint::Max(BAR_WIDTH),
        Constraint::Length(columns_of(widest.unwrap_or(0))),
    ];
    let [names, bars, texts] = Layout::horizontal(columns).areas(area);
    let mut lines: [Vec<Line>; 3] = Default::default();
    for (name, percent, text) in stages {
        lines[0].push(Line::from(format!("  {name}")));
        lines[1].push(Line::from(bar(*percent, bars.width)));
        lines[2].push(Line::from(text.as_str()));
    }
    for (lines, column) in lines.into_iter().zip([names, bars, texts]) {
        frame.render_widget(Text::from(lines), column);
    }
}

fn bar(percent: usize, width: u16) -> String {
    let inside = usize::from(width.saturating_sub(2));
    let filled = inside * percent / 100;
    let rest = inside.saturating_sub(filled);
    format!("[{}{}]", "#".repeat(filled), ".".repeat(rest))
}

/// Rounded down, so that 100 means finished. Nothing to do is finished.
fn percent(done: u64, of: u64) -> usize {
    let percent = (u128::from(done) * 100).checked_div(u128::from(of));
    percent.map_or(100, |percent| percent.min(100) as usize)
}

/// The two largest units.
fn duration(seconds: u64) -> String {
    let (hours, minutes) = (seconds / 3600, seconds / 60 % 60);
    match (hours, minutes) {
        (0, 0) => format!("{seconds}s"),
        (0, _) => format!("{minutes}m {}s", seconds % 60),
        _ => format!("{hours}h {minutes}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{assert_hides, assert_shows, rows};
    use super::*;
    use crate::events::Stage;

    const MIB: u64 = 1024 * 1024;

    struct Screen {
        run: Run,
        now: Instant,
    }

    impl Screen {
        fn new() -> Screen {
            let parent = PathBuf::from("/media/out");
            Screen {
                run: Run::new("news.example.com".to_owned(), 10, parent),
                now: Instant::now(),
            }
        }

        fn send(&mut self, event: Event) {
            self.run.on_event(event, self.now);
        }

        fn wait(&mut self, millis: u64) {
            self.now += Duration::from_millis(millis);
        }

        fn tick_after(&mut self, millis: u64) {
            self.wait(millis);
            self.run.on_tick(self.now);
        }

        fn progress(&mut self, stage: Stage, done: u64, of: u64) {
            self.send(Event::Progress { stage, done, of });
        }

        fn connections(&mut self, connected: u16) {
            self.send(Event::Connections { connected, of: 10 });
        }

        fn waiting(&mut self, seconds: u64) {
            let reason = "502 Too many connections".to_owned();
            self.send(Event::Waiting { seconds, reason });
        }

        fn started(&mut self, path: &str, bytes: u64) {
            let path = PathBuf::from(path);
            self.send(Event::PostStarted { path, bytes });
        }

        fn done(&mut self, path: &str, hash: &str, bytes: u64) {
            self.send(Event::PostDone {
                path: PathBuf::from(path),
                hash: hash.to_owned(),
                bytes,
            });
        }

        fn failed(&mut self, path: &str, reason: &str) {
            self.send(Event::PostFailed {
                path: PathBuf::from(path),
                reason: reason.to_owned(),
            });
        }

        fn rows(&self, width: u16, height: u16) -> Vec<String> {
            rows(width, height, |frame| self.run.draw(frame))
        }

        fn drawn(&self) -> String {
            self.rows(120, 30).join("\n")
        }

        fn shows(&self, text: &str) {
            assert_shows(&self.drawn(), text);
        }

        fn hides(&self, text: &str) {
            assert_hides(&self.drawn(), text);
        }
    }

    #[test]
    fn the_header_counts_connections() {
        let mut screen = Screen::new();
        screen.shows("mcyenc");
        screen.shows("news.example.com, 0 of 10 connections");
        screen.connections(7);
        screen.shows("news.example.com, 7 of 10 connections");
        screen.shows("/media/out");
    }

    #[test]
    fn a_post_shows_its_stages() {
        let mut screen = Screen::new();
        screen.started("/media/out/Movies/Movie B", 10_307_921_510);
        screen.shows("/media/out/Movies/Movie B");
        screen.shows("9.6 GB");
        screen.progress(Stage::Uploading, 7412, 13702);
        screen.shows("Uploading  [");
        screen.shows("]  54%   7,412 of 13,702 articles");
        screen.progress(Stage::Recovery, 78, 100);
        screen.shows("]  54%   7,412 of 13,702 articles");
        screen.shows("Recovery   [####################......]  78%");
    }

    #[test]
    fn a_finished_stage_goes_when_the_next_one_reports() {
        let mut screen = Screen::new();
        screen.started("/media/out/Movie", 1);
        screen.progress(Stage::Packing, 5, 5);
        screen.shows("Packing    [##########################] 100%");
        screen.progress(Stage::Uploading, 0, 8);
        screen.hides("Packing");
        screen.shows("[..........................]   0%   0 of 8 articles");
        screen.progress(Stage::Uploading, 8, 8);
        screen.progress(Stage::Checking, 2, 8);
        screen.hides("Uploading");
        screen.shows("]  25%   2 of 8 articles");
    }

    #[test]
    fn a_stage_with_nothing_to_do_is_finished() {
        let mut screen = Screen::new();
        screen.progress(Stage::Packing, 0, 0);
        screen.shows("] 100%");
    }

    #[test]
    fn finished_posts_are_listed_newest_first() {
        let mut screen = Screen::new();
        screen.started("/media/out/Movies/Movie A", 1);
        screen.progress(Stage::Uploading, 1, 2);
        screen.done("/media/out/Movies/Movie A", "a3f9c0de77", 9_771_050_598);
        screen.hides("Uploading");
        screen.started("/media/out/Clips/Clip", 1);
        screen.progress(Stage::Packing, 1, 2);
        screen.failed("/media/out/Clips/Clip", "needs 52.0 GB free in staging");
        screen.hides("Packing");
        screen.hides("/media/out/Clips");
        let screen = screen.drawn();
        let newer = "failed  Clips/Clip  needs 52.0 GB free in staging";
        let older = "uploaded  a3f9c0de...  9.1 GB  Movies/Movie A";
        assert_shows(&screen, newer);
        assert_shows(&screen, older);
        assert!(screen.find(newer) < screen.find(older));
        assert_shows(&screen, "1 uploaded   0 already uploaded   1 failed");
    }

    #[test]
    fn a_post_that_is_not_below_the_parent_has_its_full_path() {
        let mut screen = Screen::new();
        screen.failed("/media/out", "is empty");
        screen.failed("/other/Movie", "cannot be read");
        screen.shows("failed  /media/out  is empty");
        screen.shows("failed  /other/Movie  cannot be read");
    }

    #[test]
    fn counters_follow_the_events() {
        let mut screen = Screen::new();
        screen.shows("0 uploaded   0 already uploaded   0 failed   0 B/s");
        for _ in 0..1213 {
            screen.send(Event::Skipped);
        }
        screen.done("/media/out/A", "a", 1);
        screen.done("/media/out/B", "b", 1);
        screen.failed("/media/out/C", "cannot be read");
        screen.shows("2 uploaded   1,213 already uploaded   1 failed");
    }

    #[test]
    fn waiting_counts_down() {
        let mut screen = Screen::new();
        screen.waiting(32);
        screen.shows("Server not answering, next try in 32 s");
        screen.shows("502 Too many connections");
        screen.tick_after(2_000);
        screen.shows("next try in 30 s");
        screen.tick_after(40_000);
        screen.shows("next try in 0 s");
    }

    #[test]
    fn waiting_ends_with_a_connection() {
        let mut screen = Screen::new();
        screen.waiting(32);
        screen.shows("Server not answering");
        screen.connections(1);
        screen.hides("Server not answering");
        // It is gone, not only hidden.
        screen.connections(0);
        screen.hides("Server not answering");
        screen.waiting(1);
        screen.shows("Server not answering, next try in 1 s");
    }

    #[test]
    fn waiting_goes_on_without_a_connection() {
        let mut screen = Screen::new();
        screen.waiting(32);
        screen.connections(0);
        screen.progress(Stage::Recovery, 1, 2);
        screen.send(Event::Skipped);
        screen.shows("Server not answering");
    }

    #[test]
    fn waiting_is_not_drawn_while_a_connection_is_up() {
        let mut screen = Screen::new();
        screen.connections(7);
        screen.started("/media/out/Movie", 1);
        screen.progress(Stage::Packing, 1, 2);
        screen.waiting(60);
        screen.hides("Server not answering");
        screen.hides("502 Too many connections");
        screen.connections(0);
        screen.shows("Server not answering");
    }

    /// One article of 1 MiB every 100 ms.
    fn uploading(articles: u64) -> Screen {
        let mut screen = Screen::new();
        for _ in 0..articles {
            screen.wait(100);
            screen.send(Event::Sent { bytes: MIB });
        }
        screen
    }

    #[test]
    fn speed() {
        uploading(20).shows("0 failed   10.0 MB/s");
        uploading(250).shows("0 failed   10.0 MB/s");
    }

    #[test]
    fn speed_falls_when_nothing_arrives() {
        let mut screen = uploading(200);
        screen.tick_after(5_000);
        screen.shows("5.0 MB/s");
        screen.tick_after(6_000);
        screen.shows("0 failed   0 B/s");
    }

    #[test]
    fn one_article_has_no_speed() {
        let mut screen = uploading(1);
        screen.shows("0 failed   0 B/s");
        // Two that arrive together have none either.
        screen.send(Event::Sent { bytes: MIB });
        screen.shows("0 failed   0 B/s");
    }

    #[test]
    fn time_left() {
        let mut screen = uploading(100);
        screen.progress(Stage::Uploading, 60, 1400);
        screen.shows("60 of 1,400 articles   2m 14s left");
        screen.progress(Stage::Uploading, 1400, 1400);
        screen.shows("1,400 of 1,400 articles ");
        screen.hides("left");
        screen.progress(Stage::Checking, 60, 1400);
        screen.hides("left");
    }

    #[test]
    fn time_left_is_not_shown_while_it_is_unknown() {
        let mut screen = Screen::new();
        screen.progress(Stage::Uploading, 60, 1400);
        screen.shows("60 of 1,400 articles ");
        screen.hides("left");
    }

    #[test]
    fn stop_is_asked_for_once() {
        let mut screen = Screen::new();
        screen.shows("q stops (the upload continues on the next start)");
        assert_eq!(screen.run.stop(), Action::Stop);
        screen.shows("Stopping");
        screen.hides("q stops");
        assert_eq!(screen.run.stop(), Action::None);
    }

    #[test]
    fn the_summary_is_kept() {
        let mut screen = Screen::new();
        assert_eq!(screen.run.summary(), None);
        screen.send(Event::Finished(Summary::default()));
        assert_eq!(screen.run.summary(), Some(&Summary::default()));
    }

    #[test]
    fn a_plain_terminal_shows_everything() {
        let mut screen = uploading(100);
        let folder = "Some.Rather.Long.Release.Name.2019.1080p.BluRay.x264-GROUP";
        screen.started(&format!("/media/out/Movies/{folder}"), 10_307_921_510);
        screen.progress(Stage::Uploading, 7412, 13702);
        screen.progress(Stage::Recovery, 78, 100);
        for number in 0..40 {
            screen.failed(&format!("/media/out/Clip {number}"), "cannot be read");
        }
        screen.started(&format!("/media/out/Movies/{folder}"), 10_307_921_510);
        screen.progress(Stage::Uploading, 7412, 13702);
        screen.progress(Stage::Recovery, 78, 100);
        let screen = screen.rows(80, 24).join("\n");
        assert_shows(&screen, &format!("{folder}   9.6 GB"));
        assert_shows(&screen, "]  54%   7,412 of 13,702 articles   10m 29s left");
        assert_shows(&screen, "]  78%");
        assert_shows(&screen, "failed  Clip 39  cannot be read");
        assert_shows(&screen, "failed  Clip 27  cannot be read");
        assert_hides(&screen, "Clip 0 ");
        assert_shows(&screen, "q stops");
    }

    #[test]
    fn a_short_terminal_leaves_out_the_blank_rows() {
        let mut screen = Screen::new();
        screen.done("/media/out/Movie A", "a3f9c0de77", 1);
        screen.started("/media/out/Movie B", 10_307_921_510);
        screen.progress(Stage::Uploading, 7412, 13702);
        screen.waiting(32);
        let expected = [
            "/media/out",
            "1 uploaded   0 already uploaded",
            "Server not answering, next try in 32 s",
            "502 Too many connections",
            "/media/out/Movie B",
            "  Uploading  [",
            "q stops",
        ];
        let rows = screen.rows(80, 9);
        for (row, text) in rows[1..].iter().zip(expected) {
            assert_shows(row, text);
        }
    }

    #[test]
    fn durations() {
        let cases = [
            (0, "0s"),
            (59, "59s"),
            (134, "2m 14s"),
            (3600, "1h 0m"),
            (100_000, "27h 46m"),
        ];
        for (seconds, text) in cases {
            assert_eq!(duration(seconds), text);
        }
    }
}
