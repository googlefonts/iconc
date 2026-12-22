//! In-memory variable icon font compiler built on [`fontc`].
//!
//! A JSON manifest describes the fonts to build from one Glyphs source. [`Compiler`] reads the
//! source once and hands every font to `fontc` without writing intermediate files.

#![forbid(unsafe_code)]

#[cfg(feature = "cli")]
pub mod cli;
mod codepoints;
mod compiler;
mod error;
mod files;
mod ir_source;
mod manifest;
mod masters;
mod outline;
mod target;
#[cfg(test)]
mod testing;

pub use codepoints::{CodepointMap, CodepointsParser, parse_nam};
pub use compiler::{BuiltFont, Compiler, TargetInfo};
pub use error::{Error, Result};
pub use glyphs_reader::{FileReader, StdFileReader};
pub use outline::CurveMode;
