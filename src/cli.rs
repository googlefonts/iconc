//! The command line, reusable by wrappers with other file systems or codepoints formats.

use crate::codepoints::CodepointsParser;
use crate::compiler::DEFAULT_PARALLEL_FONTS;
use crate::files::{Files, at};
use crate::{Compiler, CurveMode, Result};
use clap::Parser;
use glyphs_reader::FileReader;
use std::fs;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

/// Builds variable icon fonts from a Glyphs source and a JSON manifest.
#[derive(Debug, Parser)]
#[command(name = "iconc", version)]
pub struct CliArgs {
    /// JSON manifests to build.
    #[arg(value_name = "MANIFEST", required = true)]
    pub manifests: Vec<PathBuf>,

    /// Build only this target. Can be repeated.
    #[arg(short, long = "target", value_name = "NAME")]
    pub targets: Vec<String>,

    /// List the targets instead of building them.
    #[arg(long)]
    pub list: bool,

    /// Directory for the fonts.
    #[arg(short, long, value_name = "DIR", default_value = "build")]
    pub output_dir: PathBuf,

    /// Glyphs source to use instead of the one in the manifest.
    #[arg(short = 'i', long, value_name = "PATH")]
    pub source: Option<PathBuf>,

    /// Codepoints file to use instead of the one in the manifest.
    #[arg(long, value_name = "PATH")]
    pub codepoints: Option<PathBuf>,

    /// How cubic curves become quadratic.
    #[arg(long, value_enum, default_value_t)]
    pub tt_curves: CurveMode,

    /// Number of target fonts to compile in parallel (distinct from RAYON_NUM_THREADS, which
    /// limits threads within each font).
    #[arg(
        long,
        value_name = "N",
        default_value_t = DEFAULT_PARALLEL_FONTS,
        value_parser = parse_positive_usize,
    )]
    pub parallel_fonts: usize,
}

fn parse_positive_usize(value: &str) -> std::result::Result<usize, String> {
    let parsed: usize = value.parse().map_err(|e| format!("{e}"))?;
    if parsed == 0 {
        return Err("must be at least 1".to_owned());
    }
    Ok(parsed)
}

impl CliArgs {
    /// Parses the arguments of this process, so that wrappers do not need `clap`.
    #[must_use]
    pub fn parse_args() -> Self {
        Self::parse()
    }

    /// Does what the arguments say, and reports errors on stderr.
    pub fn run(
        self,
        files: &(dyn FileReader + Sync),
        parse_codepoints: &CodepointsParser,
    ) -> ExitCode {
        let log_level = env_logger::Env::default().default_filter_or("warn");
        // A wrapper may have a logger already.
        let _ = env_logger::Builder::from_env(log_level).try_init();
        match self.try_run(files, parse_codepoints) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        }
    }

    fn try_run(
        self,
        files: &(dyn FileReader + Sync),
        parse_codepoints: &CodepointsParser,
    ) -> Result<()> {
        let codepoints = (self.codepoints.as_ref())
            .map(|path| parse_codepoints(&Files(files).read_to_string(path)?, path))
            .transpose()?;
        let compiler = Compiler {
            manifests: self.manifests,
            targets: self.targets,
            source: self.source,
            codepoints,
            curve_mode: self.tt_curves,
            parallel_fonts: self.parallel_fonts,
            files,
            parse_codepoints,
        };
        // Not `println!`, which panics when the reader of a pipe is gone.
        let mut stdout = io::stdout();
        if self.list {
            for target in compiler.list_targets()? {
                let _ = writeln!(stdout, "{} -> {}", target.name, target.output.display());
            }
            return Ok(());
        }
        for font in compiler.compile()? {
            let path = self.output_dir.join(font.output);
            let dir = path.parent().unwrap_or(&self.output_dir);
            fs::create_dir_all(dir).map_err(at(dir))?;
            fs::write(&path, font.bytes).map_err(at(&path))?;
            let _ = writeln!(stdout, "{}", path.display());
        }
        Ok(())
    }
}
