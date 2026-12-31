//! The NZB and the list of paths written for a post.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::dirs::write_private;

/// What the NZB of a post holds.
pub struct Nzb {
    pub title: String,
    pub password: String,
    pub poster: String,
    /// When it was uploaded, in seconds since the epoch.
    pub date: u64,
    pub groups: Vec<String>,
    pub files: Vec<NzbFile>,
}

/// Without the password: this ends up in logs and panics.
impl fmt::Debug for Nzb {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Nzb")
            .field("title", &self.title)
            .field("password", &format_args!("***"))
            .field("poster", &self.poster)
            .field("date", &self.date)
            .field("groups", &self.groups)
            .field("files", &self.files)
            .finish()
    }
}

/// One file of the post.
#[derive(Debug)]
pub struct NzbFile {
    pub subject: String,
    pub segments: Vec<Segment>,
}

/// One article of a file.
#[derive(Debug)]
pub struct Segment {
    pub number: u32,
    /// The encoded size.
    pub bytes: u64,
    pub message_id: String,
}

/// The NZB as XML.
pub fn render(nzb: &Nzb) -> String {
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE nzb PUBLIC \"-//newzBin//DTD NZB 1.1//EN\" \"http://www.newzbin.com/DTD/nzb/nzb-1.1.dtd\">\n\
         <nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\">\n  \
         <head>\n    \
         <meta type=\"title\">{}</meta>\n    \
         <meta type=\"password\">{}</meta>\n  \
         </head>\n",
        escape(&nzb.title),
        escape(&nzb.password),
    );
    let poster = escape(&nzb.poster);
    let groups: String = nzb
        .groups
        .iter()
        .map(|group| format!("      <group>{}</group>\n", escape(group)))
        .collect();
    for file in &nzb.files {
        xml.push_str(&format!(
            "  <file poster=\"{poster}\" date=\"{}\" subject=\"{}\">\n    \
             <groups>\n{groups}    </groups>\n    \
             <segments>\n",
            nzb.date,
            escape(&file.subject),
        ));
        for segment in &file.segments {
            xml.push_str(&format!(
                "      <segment bytes=\"{}\" number=\"{}\">{}</segment>\n",
                segment.bytes,
                segment.number,
                escape(&segment.message_id),
            ));
        }
        xml.push_str("    </segments>\n  </file>\n");
    }
    xml.push_str("</nzb>\n");
    xml
}

/// Text for an element or an attribute. TAB, LF and CR are written as
/// references: written raw, a parser makes spaces or LF of them. A character
/// XML cannot hold at all, which a folder name can, becomes U+FFFD.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t' => escaped.push_str("&#9;"),
            '\n' => escaped.push_str("&#10;"),
            '\r' => escaped.push_str("&#13;"),
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => escaped.push('\u{fffd}'),
            _ => escaped.push(character),
        }
    }
    escaped
}

/// The paths, sorted, one per line.
pub fn path_list(paths: &[PathBuf]) -> String {
    let mut lines: Vec<String> = paths
        .iter()
        .map(|path| format!("{}\n", path.display()))
        .collect();
    lines.sort();
    lines.concat()
}

/// Writes `<hash>.nzb` and `<hash>.txt` into `destination`: both or neither.
/// For the owner only: the NZB holds the password of the archive, and the
/// list says what was uploaded.
pub fn write(destination: &Path, hash: &str, nzb: &Nzb, paths: &[PathBuf]) -> io::Result<()> {
    let nzb_path = destination.join(format!("{hash}.nzb"));
    let list_path = destination.join(format!("{hash}.txt"));
    write_private(&nzb_path, render(nzb).as_bytes())?;
    write_private(&list_path, path_list(paths).as_bytes()).inspect_err(|_| {
        // Removing is all that can be done; the first error is the one to
        // report.
        let _ = fs::remove_file(&nzb_path);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Nzb {
        Nzb {
            title: "Movie B".to_string(),
            password: "Secret123".to_string(),
            poster: "abcdef <ghijkl@mnopqr.com>".to_string(),
            date: 1_800_000_000,
            groups: vec!["alt.binaries.misc".to_string(), "alt.test".to_string()],
            files: vec![
                NzbFile {
                    subject: "h [1/2] \"h.7z\" yEnc (1/2)".to_string(),
                    segments: vec![
                        Segment {
                            number: 1,
                            bytes: 739_000,
                            message_id: "one@example.com".to_string(),
                        },
                        Segment {
                            number: 2,
                            bytes: 1_234,
                            message_id: "two@example.com".to_string(),
                        },
                    ],
                },
                NzbFile {
                    subject: "h [2/2] \"h.par2\" yEnc (1/1)".to_string(),
                    segments: vec![Segment {
                        number: 1,
                        bytes: 500,
                        message_id: "three@example.com".to_string(),
                    }],
                },
            ],
        }
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn render_parses() {
        let xml = render(&sample());
        assert!(xml.starts_with(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE nzb PUBLIC \"-//newzBin//DTD NZB 1.1//EN\" \
             \"http://www.newzbin.com/DTD/nzb/nzb-1.1.dtd\">\n\
             <nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\">\n"
        ));

        let parsed = nzb_rs::Nzb::parse(&xml).unwrap();
        assert_eq!(parsed.meta.title.as_deref(), Some("Movie B"));
        assert_eq!(parsed.meta.passwords, ["Secret123"]);
        assert_eq!(parsed.files.len(), 2);
        for file in &parsed.files {
            assert_eq!(file.poster, "abcdef <ghijkl@mnopqr.com>");
            assert_eq!(file.posted_at.timestamp(), 1_800_000_000);
            assert_eq!(file.groups, ["alt.binaries.misc", "alt.test"]);
        }
        assert_eq!(parsed.files[0].subject, "h [1/2] \"h.7z\" yEnc (1/2)");
        let segments: Vec<(u32, u32, &str)> = parsed
            .files
            .iter()
            .flat_map(|file| &file.segments)
            .map(|segment| (segment.number, segment.size, segment.message_id.as_str()))
            .collect();
        assert_eq!(
            segments,
            [
                (1, 739_000, "one@example.com"),
                (2, 1_234, "two@example.com"),
                (1, 500, "three@example.com"),
            ]
        );
    }

    #[test]
    fn escapes() {
        let mut nzb = sample();
        nzb.title = "Tom & \"Jerry\" <1> 'é'".to_string();
        nzb.poster = "a&b <c@d.com>".to_string();
        let parsed = nzb_rs::Nzb::parse(render(&nzb)).unwrap();
        assert_eq!(parsed.meta.title.as_deref(), Some(nzb.title.as_str()));
        assert_eq!(parsed.files[0].poster, nzb.poster);
    }

    #[test]
    fn white_space_comes_back() {
        let mut nzb = sample();
        nzb.title = "a\tb\nc\rd\r\ne".to_string();
        nzb.poster = "f\tg\nh\ri".to_string();
        let parsed = nzb_rs::Nzb::parse(render(&nzb)).unwrap();
        assert_eq!(parsed.meta.title.as_deref(), Some(nzb.title.as_str()));
        assert_eq!(parsed.files[0].poster, nzb.poster);
    }

    #[test]
    fn a_title_xml_cannot_hold() {
        // A folder name may hold control characters, XML may not.
        let mut nzb = sample();
        nzb.title = "a\u{1}b\u{1b}c\u{ffff}d\te".to_string();
        let parsed = nzb_rs::Nzb::parse(render(&nzb)).unwrap();
        assert_eq!(
            parsed.meta.title.as_deref(),
            Some("a\u{fffd}b\u{fffd}c\u{fffd}d\te")
        );
    }

    #[test]
    fn path_list_is_sorted() {
        let paths = [
            "/out/Movie B/b.mkv",
            "/out/Movie B/Ünter titel/en.srt",
            "/out/Movie B/a & <b> \"c\".nfo",
            "/out/Movie B (2)/a",
        ]
        .map(PathBuf::from);
        assert_eq!(
            path_list(&paths),
            "/out/Movie B (2)/a\n\
             /out/Movie B/a & <b> \"c\".nfo\n\
             /out/Movie B/b.mkv\n\
             /out/Movie B/Ünter titel/en.srt\n"
        );
    }

    #[test]
    fn writes_both_files() {
        let folder = tempfile::tempdir().unwrap();
        let paths = [PathBuf::from("/out/b"), PathBuf::from("/out/a")];
        write(folder.path(), "h", &sample(), &paths).unwrap();
        assert_eq!(names(folder.path()), ["h.nzb", "h.txt"]);
        assert_eq!(
            fs::read_to_string(folder.path().join("h.nzb")).unwrap(),
            render(&sample())
        );
        assert_eq!(
            fs::read_to_string(folder.path().join("h.txt")).unwrap(),
            "/out/a\n/out/b\n"
        );
    }

    /// The NZB holds the password of the archive.
    #[cfg(unix)]
    #[test]
    fn for_the_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let folder = tempfile::tempdir().unwrap();
        write(folder.path(), "h", &sample(), &[]).unwrap();
        for name in ["h.nzb", "h.txt"] {
            let metadata = fs::metadata(folder.path().join(name)).unwrap();
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600, "{name}");
        }
    }

    #[test]
    fn debug_hides_the_password() {
        let text = format!("{:?}", sample());
        assert!(!text.contains("Secret123"), "{text}");
        assert!(text.contains("password: ***"), "{text}");
        assert!(text.contains("title: \"Movie B\""), "{text}");
        assert!(text.contains("one@example.com"), "{text}");
    }

    #[test]
    fn no_destination() {
        let folder = tempfile::tempdir().unwrap();
        let missing = folder.path().join("missing");
        let error = write(&missing, "h", &sample(), &[]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(names(folder.path()).is_empty());
    }

    #[test]
    fn second_file_fails() {
        // A folder in the list's place: the NZB is written, the list is not.
        let folder = tempfile::tempdir().unwrap();
        fs::create_dir(folder.path().join("h.txt")).unwrap();
        write(folder.path(), "h", &sample(), &[]).unwrap_err();
        assert_eq!(names(folder.path()), ["h.txt"]);
    }
}
