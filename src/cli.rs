//! Reusable CLI runner for `iconc` and thin environment-specific wrappers.

#![forbid(unsafe_code)]

use clap::Parser;
use iconc::{CompileOptions, Compiler, CurveMode, Error, FileProvider, Result};
use log::{Level, LevelFilter, Log, Metadata, Record};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

/// Optional custom parser for manifest or `--codepoints` files.
pub use iconc::CodepointsLoader;

/// Command-line arguments shared by `iconc` and thin environment-specific wrappers.
#[derive(Clone, Debug, Parser)]
#[command(
    name = "iconc",
    version = env!("CARGO_PKG_VERSION"),
    about = "In-memory Rust variable icon font compiler built on fontc"
)]
pub struct CliArgs {
    /// One or more unified JSON source manifest files to build.
    #[arg(value_name = "MANIFEST")]
    pub manifests: Vec<PathBuf>,

    /// Build only the named target ID(s) from the manifest(s) (repeatable; defaults to all).
    #[arg(short = 't', long = "target", value_name = "ID")]
    pub target: Vec<String>,

    /// List all declared target IDs and outputs from the manifest(s) and exit.
    #[arg(long = "list")]
    pub list: bool,

    /// Optional override for the `.glyphspackage` or `.glyphs` source path (single manifest only).
    #[arg(short = 'i', long = "source", value_name = "PATH")]
    pub source: Option<PathBuf>,

    /// Output root directory for compiled `.ttf` fonts.
    #[arg(short = 'o', long = "output-dir", value_name = "DIR")]
    pub output_dir: Option<PathBuf>,

    /// Optional override for the codepoints file path (standard `.nam` by default).
    #[arg(long = "codepoints", value_name = "PATH")]
    pub codepoints: Option<PathBuf>,

    /// Cubic-to-quadratic curve conversion mode (`fontc` default, or `builtin` for legacy parity).
    #[arg(long = "tt-curves", value_name = "MODE", default_value_t)]
    pub tt_curves: CurveMode,

    /// Optional Rayon worker thread count override.
    #[arg(short = 'j', long = "jobs", value_name = "N")]
    pub jobs: Option<usize>,

    /// Max variable fonts to compile concurrently in memory per source [default: auto 1..=4].
    #[arg(long = "parallel-fonts", value_name = "N")]
    pub parallel_fonts: Option<usize>,
}

impl CliArgs {
    /// Parses CLI arguments from the process environment without requiring callers to depend on
    /// `clap`.
    #[must_use]
    pub fn parse_args() -> Self {
        <Self as Parser>::parse()
    }

    /// Initializes stderr logging, handles `--list` or compiles all requested targets via `files`,
    /// and prints a summary.
    ///
    /// `--list` returns before configuring Rayon. `--jobs 0` is a no-op (leaving Rayon's default
    /// pool untouched), and `--jobs > 0` configures the global pool after checking that manifests
    /// are provided, `-o`/`--codepoints`/`--source` are non-blank, and `--source` is not combined
    /// with multiple manifests.
    pub fn run(&self, files: &dyn FileProvider) -> ExitCode {
        self.run_with_codepoints_loader(files, None)
    }

    /// Like [`CliArgs::run`], with an optional custom parser for manifest or `--codepoints` files
    /// (defaults to [`iconc::CodepointMap::load_nam`]).
    pub fn run_with_codepoints_loader(
        &self,
        files: &dyn FileProvider,
        codepoints_loader: Option<&CodepointsLoader>,
    ) -> ExitCode {
        init_logger();
        if self.list {
            return self.list_targets(files);
        }
        let started = Instant::now();
        match self.execute(files, codepoints_loader) {
            Ok(built_ttfs) => {
                if let Err(err) = print_build_summary(&built_ttfs, started.elapsed()) {
                    write_stderr(&format!("ERROR: {err}"));
                    return ExitCode::FAILURE;
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                write_stderr(&format!("ERROR: {err}"));
                ExitCode::FAILURE
            }
        }
    }

    fn list_targets(&self, files: &dyn FileProvider) -> ExitCode {
        match Compiler::new(self.manifests.clone())
            .with_file_provider(files)
            .list_targets()
        {
            Ok(targets) => {
                let mut stdout = io::stdout().lock();
                for t in targets {
                    let res = match t.clone_of {
                        Some(base) => {
                            writeln!(
                                stdout,
                                "{} -> {} (clone_of: {base})",
                                t.id,
                                t.output.display()
                            )
                        }
                        None => writeln!(stdout, "{} -> {}", t.id, t.output.display()),
                    };
                    if let Err(err) = ignore_broken_pipe(res) {
                        write_stderr(&format!("ERROR: {err}"));
                        return ExitCode::FAILURE;
                    }
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                write_stderr(&format!("ERROR: {err}"));
                ExitCode::FAILURE
            }
        }
    }

    fn configure_thread_pool(&self) {
        if let Some(num_threads) = self.jobs
            && num_threads > 0
            && let Err(err) = rayon::ThreadPoolBuilder::new()
                .num_threads(num_threads)
                .build_global()
        {
            write_stderr(&format!(
                "Warning: could not initialize Rayon thread pool with {num_threads} threads: {err}"
            ));
        }
    }

    fn execute(
        &self,
        files: &dyn FileProvider,
        codepoints_loader: Option<&CodepointsLoader>,
    ) -> Result<Vec<PathBuf>> {
        if self.manifests.is_empty() {
            return Err(Error::InvalidConfig(
                "No manifest config files provided".into(),
            ));
        }
        let output_dir = self.output_dir.as_deref().ok_or_else(|| {
            Error::InvalidConfig("Output directory is required (pass -o/--output-dir)".into())
        })?;
        if is_blank_path(output_dir) {
            return Err(Error::InvalidConfig(
                "Output directory must not be empty".into(),
            ));
        }
        if self.codepoints.as_deref().is_some_and(is_blank_path) {
            return Err(Error::InvalidConfig(
                "--codepoints override path must not be empty".into(),
            ));
        }
        if self.source.as_deref().is_some_and(is_blank_path) {
            return Err(Error::InvalidConfig(
                "--source override path must not be empty".into(),
            ));
        }
        if self.source.is_some() && self.manifests.len() > 1 {
            return Err(Error::InvalidConfig(
                "--source override cannot be used with multiple source manifests".into(),
            ));
        }
        self.configure_thread_pool();
        let opts = CompileOptions {
            targets: self.target.clone(),
            source: self.source.clone(),
            codepoints_path: self.codepoints.clone(),
            codepoints: None,
            curve_mode: self.tt_curves,
            parallel_fonts: self
                .parallel_fonts
                .unwrap_or_else(|| CompileOptions::default().parallel_fonts),
        };
        let compiler = Compiler::new(self.manifests.clone())
            .with_options(opts)
            .with_file_provider(files);
        match codepoints_loader {
            Some(loader) => compiler
                .with_codepoints_loader(loader)
                .compile_to_dir(output_dir),
            None => compiler.compile_to_dir(output_dir),
        }
    }
}

fn is_blank_path(path: &Path) -> bool {
    path.to_str().is_some_and(|s| s.trim().is_empty())
}

fn ignore_broken_pipe(res: io::Result<()>) -> io::Result<()> {
    match res {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

fn write_stderr(msg: &str) {
    #[cfg(test)]
    eprintln!("{msg}");
    #[cfg(not(test))]
    {
        let _ = writeln!(io::stderr().lock(), "{msg}");
    }
}

fn print_build_summary(built_ttfs: &[PathBuf], elapsed: Duration) -> io::Result<()> {
    let total_secs = elapsed.as_secs();
    let mut stdout = io::stdout().lock();
    ignore_broken_pipe(writeln!(
        stdout,
        "Built {} font(s) in {}m {}s ({:.2}s):",
        built_ttfs.len(),
        total_secs / 60,
        total_secs % 60,
        elapsed.as_secs_f64()
    ))?;
    for path in built_ttfs {
        ignore_broken_pipe(writeln!(stdout, "  - {}", path.display()))?;
    }
    Ok(())
}

struct StderrLogger;

impl Log for StderrLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= LevelFilter::Warn
            || (metadata.level() <= LevelFilter::Info && metadata.target().starts_with("iconc"))
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        #[cfg(test)]
        if record.level() == Level::Info {
            eprintln!("{}", record.args());
        } else {
            eprintln!(
                "[{}] {}: {}",
                record.level(),
                record.target(),
                record.args()
            );
        }
        #[cfg(not(test))]
        {
            let mut stderr = io::stderr().lock();
            if record.level() == Level::Info {
                let _ = writeln!(stderr, "{}", record.args());
            } else {
                let _ = writeln!(
                    stderr,
                    "[{}] {}: {}",
                    record.level(),
                    record.target(),
                    record.args()
                );
            }
        }
    }

    fn flush(&self) {}
}

static LOGGER: StderrLogger = StderrLogger;

fn init_logger() {
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kebab_case_flags_and_rejects_legacy_aliases() {
        let parsed = CliArgs::try_parse_from([
            "iconc",
            "a.json",
            "b.json",
            "-t",
            "my-icons",
            "--target",
            "alt-icons",
            "--list",
            "--output-dir",
            "out",
            "--codepoints",
            "icons.nam",
            "--tt-curves",
            "builtin",
            "--parallel-fonts",
            "4",
        ])
        .expect("parse kebab-case");
        assert_eq!(
            parsed.manifests,
            vec![PathBuf::from("a.json"), PathBuf::from("b.json")]
        );
        assert_eq!(parsed.target, vec!["my-icons", "alt-icons"]);
        assert!(parsed.list);
        assert_eq!(parsed.output_dir, Some(PathBuf::from("out")));
        assert_eq!(parsed.codepoints, Some(PathBuf::from("icons.nam")));
        assert_eq!(parsed.tt_curves, CurveMode::Builtin);
        assert_eq!(parsed.parallel_fonts, Some(4));

        let defaults = CliArgs::try_parse_from(["iconc"]).expect("parse defaults");
        assert_eq!(defaults.parallel_fonts, None);
        assert_eq!(defaults.tt_curves, CurveMode::Fontc);
        assert!(!defaults.list);
        assert!(defaults.target.is_empty());

        for legacy in [
            ["iconc", "-c", "a.json"].as_slice(),
            ["iconc", "--output_dir", "out"].as_slice(),
            ["iconc", "--tt_curves", "fontc"].as_slice(),
            ["iconc", "--use-avar2"].as_slice(),
            ["iconc", "--use_avar2"].as_slice(),
            ["iconc", "--parallel_fonts", "2"].as_slice(),
            ["iconc", "--nam", "icons.nam"].as_slice(),
        ] {
            assert!(
                CliArgs::try_parse_from(legacy).is_err(),
                "expected error for {legacy:?}"
            );
        }
    }

    #[test]
    fn cli_run_supports_list_target_filter_and_codepoints_flag() {
        use iconc::StdFileProvider;
        use read_fonts::{FontRef, TableProvider};

        let tmp = tempfile::tempdir().expect("tempdir");
        let src_path = tmp.path().join("sources/Cli.glyphs");
        std::fs::create_dir_all(src_path.parent().unwrap()).expect("mkdir sources");
        std::fs::write(
            &src_path,
            r#"{
.formatVersion = 3;
axes = ({ name = Fill; tag = FILL; }, { name = Weight; tag = wght; });
familyName = "Cli Icons";
fontMaster = (
  { axesValues = (0, 80); id = "M_REG"; metricValues = ({pos = 960;},{pos = 960;},{pos = 0;},{pos = 0;},{pos = 960;}); name = Regular; },
  { axesValues = (0, 126); id = "M_BOLD"; metricValues = ({pos = 960;},{pos = 960;},{pos = 0;},{pos = 0;},{pos = 960;}); name = Bold; }
);
glyphs = (
  { glyphname = .notdef; layers = (
    { layerId = "M_REG"; shapes = ({closed = 1; nodes = ((100,100,l),(860,100,l),(860,860,l),(100,860,l));}); width = 960; },
    { layerId = "M_BOLD"; shapes = ({closed = 1; nodes = ((80,80,l),(880,80,l),(880,880,l),(80,880,l));}); width = 960; }
  ); },
  { glyphname = home; unicode = 59530; layers = (
    { layerId = "M_REG"; shapes = ({closed = 1; nodes = ((100,100,l),(860,100,l),(860,860,l),(100,860,l));}); width = 960; },
    { layerId = "M_BOLD"; shapes = ({closed = 1; nodes = ((80,80,l),(880,80,l),(880,880,l),(80,880,l));}); width = 960; }
  ); }
);
metrics = ({type = ascender;},{type = "cap height";},{type = descender;},{type = "italic angle";},{type = "x-height";});
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}"#,
        )
        .expect("write glyphs");

        let nam_path = tmp.path().join("icons.nam");
        std::fs::write(&nam_path, "0xE999 home\n").expect("write nam");

        let cfg_dir = tmp.path().join("configs");
        std::fs::create_dir_all(&cfg_dir).expect("mkdir configs");
        let cfg_path = cfg_dir.join("cli.json");
        std::fs::write(
            &cfg_path,
            r#"{
  "source": "../sources/Cli.glyphs",
  "axes": [
    { "tag": "FILL", "name": "Fill", "min": 0, "default": 0, "max": 1, "map": [[0, 0], [1, 100]] },
    { "tag": "wght", "name": "Weight", "min": 400, "default": 400, "max": 700, "map": [[400, 80], [700, 126]] }
  ],
  "targets": {
    "full": { "output": "OUT/Cli[FILL,wght].ttf" },
    "nofill": { "output": "OUT/Cli[wght].ttf", "drop_axes": ["FILL"] }
  }
}"#,
        )
        .expect("write cli.json");

        // --list succeeds without -o/--output-dir.
        let list_args = CliArgs {
            manifests: vec![cfg_path.clone()],
            target: vec![],
            list: true,
            source: None,
            output_dir: None,
            codepoints: None,
            tt_curves: CurveMode::default(),
            jobs: None,
            parallel_fonts: Some(2),
        };
        assert_eq!(list_args.run(&StdFileProvider), ExitCode::SUCCESS);

        let out_dir = tmp.path().join("cli_out");
        let args = CliArgs {
            manifests: vec![cfg_path],
            target: vec!["nofill".to_owned()],
            list: false,
            source: None,
            output_dir: Some(out_dir.clone()),
            codepoints: Some(nam_path),
            tt_curves: CurveMode::Fontc,
            jobs: None,
            parallel_fonts: Some(2),
        };

        assert_eq!(args.run(&StdFileProvider), ExitCode::SUCCESS);
        let built_bytes = std::fs::read(out_dir.join("OUT/Cli[wght].ttf")).expect("read ttf");
        let fref = FontRef::new(&built_bytes).expect("parse ttf");
        assert!(
            fref.cmap()
                .expect("cmap")
                .map_codepoint(0xE999u32)
                .is_some()
        );
        assert!(!out_dir.join("OUT/Cli[FILL,wght].ttf").exists());
    }

    #[test]
    fn cli_execute_reports_missing_manifests_before_output_dir() {
        let empty = CliArgs::try_parse_from(["iconc"]).expect("parse empty");
        let err = empty
            .execute(&iconc::StdFileProvider, None)
            .expect_err("expected missing manifest error");
        assert!(
            err.to_string()
                .contains("No manifest config files provided"),
            "got: {err}"
        );
    }

    #[test]
    fn cli_execute_rejects_blank_output_and_codepoints_paths() {
        let base = CliArgs {
            manifests: vec![PathBuf::from("missing.json")],
            target: vec![],
            list: false,
            source: None,
            output_dir: Some(PathBuf::from("out")),
            codepoints: None,
            tt_curves: CurveMode::Fontc,
            jobs: None,
            parallel_fonts: None,
        };
        let err = CliArgs {
            output_dir: Some(PathBuf::from("   ")),
            ..base.clone()
        }
        .execute(&iconc::StdFileProvider, None)
        .unwrap_err();
        assert!(err.to_string().contains("Output directory"), "got: {err}");

        let err = CliArgs {
            codepoints: Some(PathBuf::from("   ")),
            ..base.clone()
        }
        .execute(&iconc::StdFileProvider, None)
        .unwrap_err();
        assert!(err.to_string().contains("--codepoints"), "got: {err}");

        let err = CliArgs {
            source: Some(PathBuf::from("   ")),
            ..base.clone()
        }
        .execute(&iconc::StdFileProvider, None)
        .unwrap_err();
        assert!(err.to_string().contains("--source"), "got: {err}");

        let err = CliArgs {
            manifests: vec![PathBuf::from("a.json"), PathBuf::from("b.json")],
            source: Some(PathBuf::from("s.glyphs")),
            ..base
        }
        .execute(&iconc::StdFileProvider, None)
        .unwrap_err();
        assert!(err.to_string().contains("multiple"), "got: {err}");
    }
}
