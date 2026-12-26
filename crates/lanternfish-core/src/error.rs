//! Error type for lanternfish-core.

use std::path::PathBuf;

/// Errors raised by lanternfish-core.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// I/O failure, with the path involved when known.
    #[error("io error at {path:?}: {source}")]
    Io {
        /// Path being read or written, if any.
        path: Option<PathBuf>,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// JSON (de)serialization failure.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// A git subprocess failed or produced unparseable output.
    #[error("git error: {0}")]
    Git(String),
    /// A git subprocess was stopped by its memory, time or output bound
    /// ([`crate::git::child`]): what it was asked is not known.
    #[error("git stopped at its {} limit", kind.as_str())]
    GitLimit {
        /// The repository it read, if one was selected.
        git_dir: Option<PathBuf>,
        /// The bound.
        kind: crate::git::child::LimitKind,
    },
    /// Input violated a contract (bad id, bad manifest, bad query, ...).
    #[error("invalid: {0}")]
    Invalid(String),
}

impl Error {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: Some(path.into()),
            source,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(source: std::io::Error) -> Self {
        Error::Io { path: None, source }
    }
}

/// Result alias for lanternfish-core.
pub type Result<T, E = Error> = std::result::Result<T, E>;
