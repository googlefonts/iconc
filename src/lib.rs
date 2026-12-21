//! In-memory variable icon font compiler built on `fontc` and unified JSON source manifests.

#![forbid(unsafe_code)]

// Allows `src/cli.rs` to also be compiled as a standalone crate without adding `clap` to `iconc`.
#[cfg(feature = "cli")]
extern crate self as iconc;

#[cfg(feature = "cli")]
pub mod cli;

pub(crate) mod compiler;
pub(crate) mod error;
pub(crate) mod features;
pub(crate) mod fileio;
pub(crate) mod glyphs_loader;
pub(crate) mod ir_source;
pub(crate) mod manifest;
pub(crate) mod nam;
pub(crate) mod pipeline;
pub(crate) mod postprocess;
pub(crate) mod remove_axis;
pub(crate) mod space;
pub(crate) mod synth;
pub(crate) mod tt_convert;

pub use crate::compiler::{BuiltFont, CompileOptions, Compiler, TargetInfo};
pub use crate::error::{Error, Result};
pub use crate::fileio::{FileProvider, StdFileProvider};
pub use crate::nam::CodepointMap;
pub use crate::tt_convert::CurveMode;

/// Optional custom parser for manifest or option `codepoints` files.
pub type CodepointsLoader = dyn Fn(&std::path::Path, &dyn FileProvider) -> Result<CodepointMap>;

/// Splits `name` into `(base, Some(suffix))` at the first `.` after index 0, or `(name, None)`
/// for unsuffixed glyphs and leading-dot glyphs such as `.notdef`.
#[must_use]
pub(crate) fn split_glyph_base(name: &str) -> (&str, Option<&str>) {
    match name.find('.') {
        Some(dot) if dot > 0 => (&name[..dot], Some(&name[dot + 1..])),
        _ => (name, None),
    }
}
