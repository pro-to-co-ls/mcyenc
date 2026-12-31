//! The recovery files.

mod create;
pub mod gf16;
mod layout;
mod packets;

pub use create::{Ctl, Par2Error, complete, create, progress_total};
pub use layout::{Layout, Recovery, layout, size_bound};

/// The creator packet's text, which everybody can read in every post. It is
/// the most common one, so a post does not stand out and the posts of one
/// person cannot be told by it.
pub const CREATOR: &str = "Created by par2cmdline version 0.8.1.";
