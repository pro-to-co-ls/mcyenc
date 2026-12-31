//! What the parts of a post hand to each other.

use std::path::PathBuf;

/// A file of the folder being uploaded.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceFile {
    pub path: PathBuf,
    /// Its name in the archive: `<folder name>/<path below it>`, with `/`.
    pub entry: String,
    pub size: u64,
    /// Which file the listing saw, where the system tells (`dirs::file_id`).
    /// Only that one is packed, whatever its name leads to by then.
    pub id: Option<(u64, u64)>,
}

/// A file of a post as it is on the server: an archive volume or a recovery
/// file.
#[derive(Debug, Clone, PartialEq)]
pub struct PostFile {
    pub name: String,
    pub size: u64,
}

/// A number with thousands separators.
pub fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// Bytes in the largest unit that leaves at least 1, with one decimal.
pub fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "";
    for larger in ["KB", "MB", "GB", "TB", "PB"] {
        // What would be rounded to 1024.0 is 1.0 of the next one.
        if value < 1023.95 {
            break;
        }
        value /= 1024.0;
        unit = larger;
    }
    if unit.is_empty() {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_grouped() {
        let cases = [
            (0, "0"),
            (999, "999"),
            (7412, "7,412"),
            (1_234_567, "1,234,567"),
        ];
        for (number, text) in cases {
            assert_eq!(grouped(number), text);
        }
    }

    #[test]
    fn sizes() {
        let cases = [
            (0, "0 B"),
            (1023, "1023 B"),
            (1024, "1.0 KB"),
            (9_771_050_598, "9.1 GB"),
            (32_715_571, "31.2 MB"),
            ((1 << 20) - 1, "1.0 MB"),
            (u64::MAX, "16384.0 PB"),
        ];
        for (bytes, text) in cases {
            assert_eq!(size(bytes), text);
        }
    }
}
