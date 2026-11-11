//! Error type shared by the whole SDK.

use std::time::Duration;

/// Everything that can go wrong while driving a `zerostack` process.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// No `zerostack` executable was found (neither `ZS_BIN` nor `PATH`).
    #[error("zerostack binary not found: set ZS_BIN or put `zerostack` on PATH")]
    BinaryNotFound,

    /// The command line the SDK was asked to build cannot be valid.
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),

    /// `spawn` failed; the process never started.
    #[error("failed to spawn zerostack: {0}")]
    Spawn(#[source] std::io::Error),

    /// Filesystem or pipe failure around an already running process.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// A wait elapsed before the process finished.
    #[error("timed out after {0:?}")]
    Timeout(Duration),

    /// The process exited with a non-zero status.
    #[error("zerostack exited with code {code:?}: {stderr_tail}")]
    Exit {
        code: Option<i32>,
        stderr_tail: String,
    },

    /// Output or on-disk data did not match what the SDK expects.
    #[error("protocol error: {0}")]
    Protocol(String),

    /// The feature needs a `zerostack` build that has it compiled in.
    #[error("unsupported: this zerostack build has no {feature} support ({hint})")]
    Unsupported { feature: &'static str, hint: String },

    /// The upstream installation script failed.
    #[error("failed to install zerostack: {0}")]
    Install(String),
}

/// Convenience alias for SDK results.
pub type Result<T> = std::result::Result<T, Error>;
