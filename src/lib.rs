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
/// for unsuffixed glyphs (including leading-dot glyphs without a later `.`, such as `.notdef`).
#[must_use]
pub(crate) fn split_glyph_base(name: &str) -> (&str, Option<&str>) {
    let start = name.chars().next().map_or(0, char::len_utf8);
    match name[start..].find('.') {
        Some(rel) => {
            let dot = start + rel;
            (&name[..dot], Some(&name[dot + 1..]))
        }
        None => (name, None),
    }
}

#[cfg(test)]
mod tests {
    use super::split_glyph_base;

    #[test]
    fn split_glyph_base_handles_leading_dot_and_utf8() {
        assert_eq!(split_glyph_base(""), ("", None));
        assert_eq!(split_glyph_base("."), (".", None));
        assert_eq!(split_glyph_base(".."), (".", Some("")));
        assert_eq!(split_glyph_base(".notdef"), (".notdef", None));
        assert_eq!(split_glyph_base(".notdef.alt"), (".notdef", Some("alt")));
        assert_eq!(
            split_glyph_base(".notdef.alt.fill"),
            (".notdef", Some("alt.fill"))
        );
        assert_eq!(split_glyph_base("home"), ("home", None));
        assert_eq!(split_glyph_base("home.fill"), ("home", Some("fill")));
        assert_eq!(
            split_glyph_base("home.alt.fill"),
            ("home", Some("alt.fill"))
        );
        assert_eq!(split_glyph_base("é"), ("é", None));
        assert_eq!(split_glyph_base("é.alt"), ("é", Some("alt")));
        assert_eq!(split_glyph_base("日.alt.fill"), ("日", Some("alt.fill")));
    }
}
