//! Error types for `iconc`.

use std::path::PathBuf;
use thiserror::Error;

/// Convenience result alias using [`enum@Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// Errors produced while loading configs/sources, synthesizing masters, or compiling fonts.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// Filesystem read, write, or directory listing failure.
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// JSON manifest deserialization failure.
    #[error("JSON parse error in {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    /// Semantic validation error in a manifest, target, or CLI option.
    #[error("Configuration validation error: {0}")]
    InvalidConfig(String),

    /// Input source or namelist parsing error.
    #[error("Parse error: {0}")]
    Parse(String),

    /// Failure returned by `fontc` compilation.
    #[error("fontc compilation error: {0}")]
    Fontc(String),

    /// Failure while synthesizing intermediate variation masters.
    #[error("Master synthesis error: {0}")]
    Synth(String),

    /// OpenType binary table parsing or serialization error.
    #[error("OpenType table error in {path}: {message}")]
    FontTable { path: PathBuf, message: String },

    /// Unexpected panic caught on a compilation job (matching `fontc::Error::Panic`).
    #[error("Compilation panicked: {0}")]
    Panic(String),
}

impl Error {
    /// Constructs an [`Error::Io`] associated with `path`.
    #[must_use]
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// Constructs an [`Error::FontTable`] associated with `path`.
    #[must_use]
    pub(crate) fn font_table(path: impl Into<PathBuf>, message: impl Into<String>) -> Self {
        Self::FontTable {
            path: path.into(),
            message: message.into(),
        }
    }
}
