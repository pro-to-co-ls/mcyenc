//! The command line: --help and --version.

/// What the program was asked to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Cli {
    Run,
    Help,
    Version,
    Unknown(String),
}

/// Reads the arguments after the program name. The first one decides.
pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Cli {
    match args.into_iter().next() {
        None => Cli::Run,
        Some(arg) => match arg.as_str() {
            "-h" | "--help" => Cli::Help,
            "-V" | "--version" => Cli::Version,
            _ => Cli::Unknown(arg),
        },
    }
}

/// The text of `--help`.
pub fn help() -> String {
    [
        "Usage: mcyenc [--help | --version]",
        "  -h, --help     Show this help",
        "  -V, --version  Show the version",
    ]
    .join("\n")
}

/// The text of `--version`.
pub fn version() -> String {
    format!("mcyenc {}", crate::VERSION)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Cli {
        parse(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn no_arguments_runs() {
        assert_eq!(parsed(&[]), Cli::Run);
    }

    #[test]
    fn help_and_version() {
        assert_eq!(parsed(&["--help"]), Cli::Help);
        assert_eq!(parsed(&["-h"]), Cli::Help);
        assert_eq!(parsed(&["--version"]), Cli::Version);
        assert_eq!(parsed(&["-V"]), Cli::Version);
    }

    #[test]
    fn unknown_argument() {
        assert_eq!(parsed(&["--foo"]), Cli::Unknown("--foo".to_string()));
    }

    #[test]
    fn help_is_a_usage_line_and_two_options() {
        assert_eq!(
            help(),
            "Usage: mcyenc [--help | --version]\n  -h, --help     Show this help\n  -V, --version  Show the version"
        );
    }

    #[test]
    fn version_of_a_test_build() {
        assert_eq!(version(), "mcyenc dev");
    }
}
