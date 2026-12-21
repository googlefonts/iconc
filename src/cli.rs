//! Reusable CLI runner for `iconc` and thin environment-specific wrappers.

#![forbid(unsafe_code)]

use clap::Parser;
use iconc::{CompileOptions, Compiler, CurveMode, Error, FileProvider, Result, TargetInfo};
use log::{Level, LevelFilter, Log, Metadata, Record};
use std::collections::HashSet;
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
    /// pool untouched), and `--jobs > 0` defers Rayon global thread pool initialization until
    /// upfront validation (`output_dir`, `--codepoints`, manifests/`--source`, requested `-t` IDs,
    /// and duplicate selected output paths) passes.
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
                print_build_summary(&built_ttfs, started.elapsed());
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("ERROR: {err}");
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
                for t in targets {
                    match t.clone_of {
                        Some(base) => {
                            println!("{} -> {} (clone_of: {base})", t.id, t.output.display());
                        }
                        None => println!("{} -> {}", t.id, t.output.display()),
                    }
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("ERROR: {err}");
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
            eprintln!(
                "Warning: could not initialize Rayon thread pool with {num_threads} threads: {err}"
            );
        }
    }

    fn execute(
        &self,
        files: &dyn FileProvider,
        codepoints_loader: Option<&CodepointsLoader>,
    ) -> Result<Vec<PathBuf>> {
        self.execute_with(files, codepoints_loader, || self.configure_thread_pool())
    }

    fn execute_with(
        &self,
        files: &dyn FileProvider,
        codepoints_loader: Option<&CodepointsLoader>,
        configure_pool: impl FnOnce(),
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
        let compiler = match codepoints_loader {
            Some(loader) => compiler.with_codepoints_loader(loader),
            None => compiler,
        };
        // Defer Rayon's once-per-process global pool initialization until cheap upfront
        // validation (manifest loading, `--source`, `--codepoints`, target IDs, and duplicate
        // selected output paths) passes.
        if self.jobs.is_some_and(|n| n > 0)
            && !self.codepoints.as_deref().is_some_and(is_blank_path)
        {
            let listed = compiler.list_targets()?;
            if self
                .target
                .iter()
                .all(|req| listed.iter().any(|t| t.id == *req))
            {
                validate_unique_selected_outputs(&listed, &self.target)?;
                configure_pool();
            }
        }
        compiler.compile_to_dir(output_dir)
    }
}

fn validate_unique_selected_outputs(listed: &[TargetInfo], targets: &[String]) -> Result<()> {
    let selected: Option<HashSet<&str>> =
        (!targets.is_empty()).then(|| targets.iter().map(String::as_str).collect());
    let mut seen: HashSet<&Path> = HashSet::new();
    if let Some(dup) = listed
        .iter()
        .filter(|t| selected.as_ref().is_none_or(|s| s.contains(t.id.as_str())))
        .map(|t| t.output.as_path())
        .find(|&out| !seen.insert(out))
    {
        return Err(Error::InvalidConfig(format!(
            "Duplicate output path '{}' across selected targets",
            dup.display()
        )));
    }
    Ok(())
}

fn is_blank_path(path: &Path) -> bool {
    path.to_str().is_some_and(|s| s.trim().is_empty())
}

fn print_build_summary(built_ttfs: &[PathBuf], elapsed: Duration) {
    let total_secs = elapsed.as_secs();
    println!(
        "Built {} font(s) in {}m {}s ({:.2}s):",
        built_ttfs.len(),
        total_secs / 60,
        total_secs % 60,
        elapsed.as_secs_f64()
    );
    for path in built_ttfs {
        println!("  - {}", path.display());
    }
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
    fn cli_execute_defers_thread_pool_past_upfront_validation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest = tmp.path().join("valid.json");
        std::fs::write(
            &manifest,
            r#"{"source":"missing.glyphs","targets":{"a":{"output":"OUT/A.ttf"}}}"#,
        )
        .expect("write manifest");
        let out_dir = tmp.path().join("out");

        let run_case = |args: CliArgs| {
            let mut configured = false;
            let err = args
                .execute_with(&iconc::StdFileProvider, None, || configured = true)
                .expect_err("expected error");
            (configured, err.to_string())
        };
        let base_args = CliArgs {
            manifests: vec![manifest],
            target: vec![],
            list: false,
            source: None,
            output_dir: Some(out_dir),
            codepoints: None,
            tt_curves: CurveMode::Fontc,
            jobs: Some(2),
            parallel_fonts: None,
        };

        let (configured, msg) = run_case(CliArgs {
            manifests: vec![tmp.path().join("missing.json")],
            output_dir: Some(PathBuf::from("   ")),
            ..base_args.clone()
        });
        assert!(!configured);
        assert!(
            msg.contains("Output directory must not be empty"),
            "got: {msg}"
        );

        let (configured, _) = run_case(CliArgs {
            manifests: vec![tmp.path().join("missing.json")],
            ..base_args.clone()
        });
        assert!(!configured);

        let (configured, msg) = run_case(CliArgs {
            codepoints: Some(PathBuf::from("   ")),
            ..base_args.clone()
        });
        assert!(!configured);
        assert!(msg.contains("--codepoints"), "got: {msg}");

        let (configured, msg) = run_case(CliArgs {
            target: vec!["bogus".to_owned()],
            ..base_args.clone()
        });
        assert!(!configured);
        assert!(msg.contains("bogus"), "got: {msg}");

        let (configured, _) = run_case(CliArgs {
            target: vec!["a".to_owned()],
            ..base_args
        });
        assert!(
            configured,
            "pool should initialize once upfront validation passes"
        );
    }

    #[test]
    fn cli_execute_rejects_duplicate_selected_outputs_before_thread_pool() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest_a = tmp.path().join("a.json");
        let manifest_b = tmp.path().join("b.json");
        std::fs::write(
            &manifest_a,
            r#"{"source":"missing_a.glyphs","targets":{"a":{"output":"OUT/Shared.ttf"}}}"#,
        )
        .expect("write a.json");
        std::fs::write(
            &manifest_b,
            r#"{"source":"missing_b.glyphs","targets":{"b":{"output":"OUT/Shared.ttf"}}}"#,
        )
        .expect("write b.json");

        let run_case = |args: CliArgs| {
            let mut configured = false;
            let err = args
                .execute_with(&iconc::StdFileProvider, None, || configured = true)
                .expect_err("expected error");
            (configured, err)
        };
        let base_args = CliArgs {
            manifests: vec![manifest_a, manifest_b],
            target: vec![],
            list: false,
            source: None,
            output_dir: Some(tmp.path().join("out")),
            codepoints: None,
            tt_curves: CurveMode::Fontc,
            jobs: Some(2),
            parallel_fonts: None,
        };

        // Implicitly selecting all targets across both manifests collides before pool init.
        let (configured, err) = run_case(base_args.clone());
        assert!(!configured);
        assert!(matches!(err, Error::InvalidConfig(_)), "got: {err}");
        assert!(
            err.to_string()
                .contains("Duplicate output path 'OUT/Shared.ttf' across selected targets"),
            "got: {err}"
        );

        // Explicitly selecting both colliding targets also fails before pool init.
        let (configured, err) = run_case(CliArgs {
            target: vec!["a".to_owned(), "b".to_owned()],
            ..base_args.clone()
        });
        assert!(!configured);
        assert!(matches!(err, Error::InvalidConfig(_)), "got: {err}");

        // Unknown target still takes precedence over duplicate selected outputs.
        let (configured, err) = run_case(CliArgs {
            target: vec!["a".to_owned(), "b".to_owned(), "bogus".to_owned()],
            ..base_args.clone()
        });
        assert!(!configured);
        assert!(err.to_string().contains("bogus"), "got: {err}");

        // Selecting a single target twice (`-t a -t a`) is not a duplicate output; the pool
        // initializes and execution proceeds to loading the source.
        let (configured, err) = run_case(CliArgs {
            target: vec!["a".to_owned(), "a".to_owned()],
            ..base_args
        });
        assert!(
            configured,
            "duplicate -t flag for the same target should not be treated as a colliding output"
        );
        assert!(
            !err.to_string().contains("Duplicate output path"),
            "got: {err}"
        );
    }
}
