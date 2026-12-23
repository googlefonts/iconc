//! Error type.

/// Result of an `iconc` operation.
pub type Result<T> = std::result::Result<T, Error>;

/// Why the fonts could not be built.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A file could not be read or written; the message names it.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// The options, a manifest, or a codepoints file are invalid.
    #[error("{0}")]
    InvalidConfig(String),

    /// The Glyphs source cannot be built.
    #[error("{0}")]
    InvalidSource(String),

    /// `fontc` could not compile a font.
    #[error("{0}")]
    Fontc(String),
}
