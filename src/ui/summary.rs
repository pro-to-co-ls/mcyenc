//! What is left on the terminal when the program is gone.

use crate::events::Summary;
use crate::types::grouped;

/// More failures than this are only counted.
const LISTED: usize = 20;

/// The lines to print once the terminal is restored, without a newline at the
/// end.
pub fn summary_text(summary: &Summary) -> String {
    let failed = summary.failed.len();
    let mut lines = vec![format!(
        "Done: {} uploaded, {} failed, {} already uploaded",
        grouped(summary.uploaded),
        grouped(failed as u64),
        grouped(summary.already),
    )];
    lines.extend(
        summary
            .stopped
            .iter()
            .map(|reason| format!("Stopped: {reason}")),
    );
    lines.extend(
        summary
            .failed
            .iter()
            .take(LISTED)
            .map(|failure| format!("failed  {}  {}", failure.path.display(), failure.reason)),
    );
    if failed > LISTED {
        let more = grouped((failed - LISTED) as u64);
        lines.push(format!("and {more} more in mcyenc.log"));
    }
    let printable = lines.iter().map(|line| printable(line));
    printable.collect::<Vec<_>>().join("\n")
}

/// A folder's name and a server's answer can hold what a terminal acts on.
/// The screens need no such step: `ratatui` leaves it out.
fn printable(line: &str) -> String {
    line.replace(char::is_control, "?")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Failure;

    fn failures(count: usize) -> Vec<Failure> {
        (1..=count)
            .map(|number| Failure {
                path: format!("/media/out/Clip {number}").into(),
                reason: "cannot be read".to_owned(),
            })
            .collect()
    }

    #[test]
    fn a_run_to_the_end() {
        let summary = Summary {
            uploaded: 9,
            already: 1213,
            failed: failures(1),
            stopped: None,
        };
        let expected = "Done: 9 uploaded, 1 failed, 1,213 already uploaded\n\
                        failed  /media/out/Clip 1  cannot be read";
        assert_eq!(summary_text(&summary), expected);
    }

    #[test]
    fn a_run_that_was_stopped() {
        let summary = Summary {
            stopped: Some("400 Service temporarily unavailable".to_owned()),
            ..Summary::default()
        };
        let expected = "Done: 0 uploaded, 0 failed, 0 already uploaded\n\
                        Stopped: 400 Service temporarily unavailable";
        assert_eq!(summary_text(&summary), expected);
    }

    #[test]
    fn twenty_failures_are_listed() {
        let summary = Summary {
            failed: failures(25),
            ..Summary::default()
        };
        let text = summary_text(&summary);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 22);
        assert_eq!(lines[1], "failed  /media/out/Clip 1  cannot be read");
        assert_eq!(lines[20], "failed  /media/out/Clip 20  cannot be read");
        assert_eq!(lines[21], "and 5 more in mcyenc.log");

        let summary = Summary {
            failed: failures(20),
            ..Summary::default()
        };
        assert_eq!(summary_text(&summary).lines().count(), 21);
    }

    #[test]
    fn control_characters_do_not_reach_the_terminal() {
        let summary = Summary {
            failed: vec![Failure {
                path: "/media/out/a\nb".into(),
                reason: "441 \u{1b}[2J".to_owned(),
            }],
            stopped: Some("400 \u{7}".to_owned()),
            ..Summary::default()
        };
        let expected = "Done: 0 uploaded, 1 failed, 0 already uploaded\n\
                        Stopped: 400 ?\n\
                        failed  /media/out/a?b  441 ?[2J";
        assert_eq!(summary_text(&summary), expected);
    }
}
