//! mcyenc uploads folders to Usenet as encrypted, anonymous posts.

pub mod cli;
pub mod config;
pub mod dirs;
pub mod events;
pub mod ident;
pub mod log;
pub mod names;
pub mod nntp;
pub mod nzb;
pub mod pack;
pub mod par2;
pub mod plan;
pub mod post;
pub mod run;
pub mod state;
pub mod types;
pub mod ui;
pub mod walk;
pub mod yenc;

/// What `mcyenc --version` prints: the tag on a release, what git says about
/// the checkout from `make build`, `dev` from a bare cargo build.
pub const VERSION: &str = match option_env!("MCYENC_VERSION") {
    Some(version) if !version.is_empty() => version,
    _ => "dev",
};
