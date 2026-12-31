//! The names of a post's files, as they are on the server.

/// Volume `number` (from 1) of `total`: `<hash>.7z` when it is the only one,
/// otherwise `<hash>.7z.001` and so on.
pub fn volume_name(hash: &str, number: u32, total: u32) -> String {
    if total == 1 {
        format!("{hash}.7z")
    } else {
        format!("{hash}.7z.{number:03}")
    }
}

/// The recovery file holding `count` slices from `first`. None is the index.
pub fn par2_name(hash: &str, first: u32, count: u32) -> String {
    if count == 0 {
        format!("{hash}.par2")
    } else {
        format!("{hash}.vol{first:03}+{count:03}.par2")
    }
}

/// Whether a file of a post is a recovery file and not an archive volume.
pub fn is_recovery(name: &str) -> bool {
    name.ends_with(".par2")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volumes() {
        assert_eq!(volume_name("h", 1, 1), "h.7z");
        assert_eq!(volume_name("h", 3, 12), "h.7z.003");
        assert_eq!(volume_name("h", 1000, 1200), "h.7z.1000");
    }

    #[test]
    fn recovery_files() {
        assert_eq!(par2_name("h", 0, 0), "h.par2");
        assert_eq!(par2_name("h", 3, 4), "h.vol003+004.par2");
    }

    #[test]
    fn recovery_or_volume() {
        assert!(is_recovery("h.par2"));
        assert!(is_recovery("h.vol003+004.par2"));
        assert!(!is_recovery("h.7z.001"));
    }
}
