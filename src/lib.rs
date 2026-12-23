//! In-memory variable icon font compiler built on `fontc` and unified JSON source manifests.

#![forbid(unsafe_code)]

// Allows `src/cli.rs` to also be compiled as a standalone crate without adding `clap` to `iconc`.
#[cfg(feature = "cli")]
extern crate self as iconc;

#[cfg(feature = "cli")]
pub mod cli;

mod codepoints;
pub(crate) mod compiler;
pub(crate) mod error;
mod files;
pub(crate) mod ir_source;
mod manifest;
mod masters;
mod outline;
pub(crate) mod pipeline;
mod target;
#[cfg(test)]
mod testing;

pub use crate::codepoints::{CodepointMap, CodepointsParser, parse_nam};
pub use crate::compiler::{BuiltFont, CompileOptions, Compiler, TargetInfo};
pub use crate::error::{Error, Result};
pub use crate::outline::CurveMode;
pub use glyphs_reader::{FileReader, StdFileReader};

/// Optional custom parser for manifest or option `codepoints` files.
pub type CodepointsLoader =
    dyn Fn(&std::path::Path, &(dyn FileReader + Sync)) -> Result<CodepointMap>;
