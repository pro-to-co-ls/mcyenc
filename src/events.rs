//! What a run reports while it works.

use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Packing,
    Recovery,
    Uploading,
    Checking,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Connections {
        connected: u16,
        of: u16,
    },
    Waiting {
        seconds: u64,
        reason: String,
    },
    /// One more folder that was already uploaded.
    Skipped,
    PostStarted {
        path: PathBuf,
        bytes: u64,
    },
    /// `Uploading` and `Checking` count articles, the others bytes.
    Progress {
        stage: Stage,
        done: u64,
        of: u64,
    },
    /// The source bytes of one article the server took, for the speed.
    Sent {
        bytes: u64,
    },
    PostDone {
        path: PathBuf,
        hash: String,
        bytes: u64,
    },
    PostFailed {
        path: PathBuf,
        reason: String,
    },
    Finished(Summary),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub uploaded: u64,
    pub already: u64,
    pub failed: Vec<Failure>,
    /// Why the run ended before the last folder.
    pub stopped: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub path: PathBuf,
    pub reason: String,
}
