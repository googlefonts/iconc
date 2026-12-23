//! High-level multi-target variable icon font [`Compiler`] API.

use crate::CodepointsLoader;
use crate::codepoints::{CodepointMap, parse_nam};
use crate::error::{Error, Result};
use crate::files::{Files, at};
use crate::manifest::Manifest;
use crate::outline::CurveMode;
use crate::pipeline;
use fontdrasil::util::component_cycles;
use glyphs_reader::{FileReader, Font, StdFileReader};
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One compiled `.ttf` font held in memory.
#[derive(Clone, Debug)]
pub struct BuiltFont {
    pub label: String,
    pub output_path: PathBuf,
    pub bytes: Vec<u8>,
}

/// Summary metadata for one declared target in a JSON manifest (returned by
/// [`Compiler::list_targets`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetInfo {
    pub id: String,
    pub output: PathBuf,
    pub source: PathBuf,
}

/// Runtime overrides applied by [`Compiler`] when compiling unified JSON source manifests.
#[derive(Clone, Debug)]
pub struct CompileOptions {
    /// Optional target ID filter; empty builds every target declared in the input manifest(s).
    pub targets: Vec<String>,
    /// Optional override for the `.glyphspackage` (or `.glyphs`) source path (single manifest only).
    pub source: Option<PathBuf>,
    /// Optional override for the codepoints file path.
    pub codepoints_path: Option<PathBuf>,
    /// Optional in-memory codepoints map override (takes precedence over `codepoints_path` and
    /// manifest `codepoints`).
    pub codepoints: Option<Arc<CodepointMap>>,
    /// Cubic-to-quadratic curve conversion strategy (default: [`CurveMode::Fontc`]).
    pub curve_mode: CurveMode,
    /// Max targets compiled concurrently per source (defaults to CPU count clamped to `1..=4`).
    pub parallel_fonts: usize,
}

impl Default for CompileOptions {
    fn default() -> Self {
        let parallel_fonts = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 4))
            .unwrap_or(3);
        Self {
            targets: Vec::new(),
            source: None,
            codepoints_path: None,
            codepoints: None,
            curve_mode: CurveMode::default(),
            parallel_fonts,
        }
    }
}

/// High-level compiler for one or more unified JSON source manifests.
///
/// Each manifest groups all output variable fonts sharing a single `.glyphspackage` source so
/// the source is loaded once.
pub struct Compiler<'a> {
    inputs: Vec<PathBuf>,
    options: CompileOptions,
    files: &'a (dyn FileReader + Sync),
    codepoints_loader: Option<&'a CodepointsLoader>,
}

impl<'a> Compiler<'a> {
    /// Creates a compiler for `inputs` using [`StdFileReader`] and default [`CompileOptions`].
    pub fn new(inputs: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            inputs: inputs.into_iter().collect(),
            options: CompileOptions::default(),
            files: &StdFileReader,
            codepoints_loader: None,
        }
    }

    /// Applies runtime overrides (`targets`, `source`, `codepoints`, `curve_mode`, etc.).
    pub fn with_options(self, options: CompileOptions) -> Self {
        Self { options, ..self }
    }

    /// Overrides the file reader (e.g. a virtual or remote filesystem).
    pub fn with_file_provider(self, files: &'a (dyn FileReader + Sync)) -> Self {
        Self { files, ..self }
    }

    /// Overrides the parser used for manifest or [`CompileOptions::codepoints_path`] files
    /// (defaults to [`parse_nam`]).
    pub fn with_codepoints_loader(self, loader: &'a CodepointsLoader) -> Self {
        Self {
            codepoints_loader: Some(loader),
            ..self
        }
    }

    /// Lists all targets declared across the input manifest(s) without loading any font sources.
    pub fn list_targets(&self) -> Result<Vec<TargetInfo>> {
        let manifests = self.load_manifests()?;
        Ok(manifests
            .iter()
            .flat_map(|manifest| {
                let source_path = self.options.source.as_deref().unwrap_or(&manifest.source);
                manifest.targets.iter().map(move |(id, target)| TargetInfo {
                    id: id.clone(),
                    output: target.output.clone(),
                    source: source_path.to_path_buf(),
                })
            })
            .collect())
    }

    /// Compiles selected targets purely in memory, streaming each [`BuiltFont`] (with relative
    /// `output_path`) to `on_font` on the calling thread with zero disk writes.
    pub fn compile_streaming<F>(&self, on_font: F) -> Result<()>
    where
        F: FnMut(BuiltFont) -> Result<()>,
    {
        self.compile_impl(None, on_font)
    }

    /// Compiles selected targets purely in memory and returns the resulting [`BuiltFont`]s sorted
    /// by `output_path`.
    pub fn compile(&self) -> Result<Vec<BuiltFont>> {
        let mut built = Vec::new();
        self.compile_streaming(|font| {
            built.push(font);
            Ok(())
        })?;
        built.sort_by(|a, b| a.output_path.cmp(&b.output_path));
        Ok(built)
    }

    /// Compiles selected targets and writes each `.ttf` under `output_dir`, returning the written
    /// output paths sorted ascending.
    pub fn compile_to_dir(&self, output_dir: &Path) -> Result<Vec<PathBuf>> {
        if is_blank_path(output_dir) {
            return Err(Error::InvalidConfig(
                "Output directory must not be empty".into(),
            ));
        }
        let mut written = Vec::new();
        self.compile_impl(Some(output_dir), |font| {
            if let Some(parent) = font.output_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent).map_err(at(parent))?;
            }
            std::fs::write(&font.output_path, &font.bytes).map_err(at(&font.output_path))?;
            written.push(font.output_path);
            Ok(())
        })?;
        written.sort();
        Ok(written)
    }

    fn load_manifests(&self) -> Result<Vec<Manifest>> {
        if self.inputs.is_empty() {
            return Err(Error::InvalidConfig(
                "No manifest config files provided".into(),
            ));
        }
        let manifests: Vec<Manifest> = self
            .inputs
            .iter()
            .map(|p| Manifest::load(p, &Files(self.files)))
            .collect::<Result<_>>()?;
        if let Some(src) = self.options.source.as_deref()
            && is_blank_path(src)
        {
            return Err(Error::InvalidConfig(
                "--source override path must not be empty".into(),
            ));
        }
        if let Some(cp) = self.options.codepoints_path.as_deref()
            && is_blank_path(cp)
        {
            return Err(Error::InvalidConfig(
                "--codepoints override path must not be empty".into(),
            ));
        }
        if self.options.source.is_some() && manifests.len() > 1 {
            return Err(Error::InvalidConfig(
                "--source override cannot be used with multiple source manifests".into(),
            ));
        }
        Ok(manifests)
    }

    fn load_codepoints_file(&self, path: &Path) -> Result<CodepointMap> {
        match self.codepoints_loader {
            Some(load) => load(path, self.files),
            None => parse_nam(&Files(self.files).read_to_string(path)?, path),
        }
    }

    fn compile_impl<O>(&self, output_dir: Option<&Path>, mut on_font: O) -> Result<()>
    where
        O: FnMut(BuiltFont) -> Result<()>,
    {
        let mut manifests = self.load_manifests()?;
        let selected: Option<HashSet<String>> = if self.options.targets.is_empty() {
            None
        } else {
            let mut all_id_set: HashSet<&str> = HashSet::new();
            let mut all_ids: Vec<&str> = Vec::new();
            for id in manifests
                .iter()
                .flat_map(|m| m.targets.keys().map(String::as_str))
            {
                if all_id_set.insert(id) {
                    all_ids.push(id);
                }
            }
            if let Some(unknown) = self
                .options
                .targets
                .iter()
                .find(|req| !all_id_set.contains(req.as_str()))
            {
                return Err(Error::InvalidConfig(format!(
                    "Unknown target '{unknown}'. Available targets: {}",
                    all_ids.join(", ")
                )));
            }
            Some(self.options.targets.iter().cloned().collect())
        };
        if let Some(selected) = selected.as_ref() {
            for manifest in &mut manifests {
                manifest.targets.retain(|id, _| selected.contains(id));
            }
            manifests.retain(|manifest| !manifest.targets.is_empty());
        }
        validate_unique_outputs(&manifests)?;

        let shared_override_codepoints = match (
            self.options.codepoints.as_ref(),
            self.options.codepoints_path.as_deref(),
        ) {
            (None, Some(path)) => Some(self.load_codepoints_file(path)?),
            _ => None,
        };
        let override_codepoints = self
            .options
            .codepoints
            .as_deref()
            .or(shared_override_codepoints.as_ref());

        for manifest in &manifests {
            let source_path = self.options.source.as_deref().unwrap_or(&manifest.source);
            let source = load_font(source_path, &Files(self.files))?;
            let codepoints = match (override_codepoints, manifest.codepoints.as_deref()) {
                (Some(cp), _) => Cow::Borrowed(cp),
                (None, Some(path)) => Cow::Owned(self.load_codepoints_file(path)?),
                (None, None) => Cow::default(),
            };
            pipeline::compile_plan_streaming(
                source,
                manifest,
                &codepoints,
                output_dir,
                self.options.parallel_fonts,
                self.options.curve_mode,
                &mut on_font,
            )?;
        }
        Ok(())
    }
}

fn is_blank_path(path: &Path) -> bool {
    path.to_str().is_some_and(|s| s.trim().is_empty())
}

fn load_font(path: &Path, files: &Files) -> Result<Font> {
    let font = Font::load_with_reader(path, files).map_err(|e| match e {
        glyphs_reader::error::Error::IoError(e) => Error::Io(e),
        e => Error::InvalidSource(format!("{}: {e}", path.display())),
    })?;
    if let Some(name) = component_cycles(&font.glyphs).first() {
        return Err(Error::InvalidSource(format!(
            "'{name}' is a component of itself"
        )));
    }
    Ok(font)
}

fn validate_unique_outputs(manifests: &[Manifest]) -> Result<()> {
    let mut seen: HashSet<&Path> = HashSet::new();
    let dup = manifests
        .iter()
        .flat_map(|m| m.targets.values())
        .map(|t| t.output.as_path())
        .find(|&out| !seen.insert(out));
    if let Some(dup) = dup {
        return Err(Error::InvalidConfig(format!(
            "Duplicate output path '{}' across selected targets",
            dup.display()
        )));
    }
    Ok(())
}
