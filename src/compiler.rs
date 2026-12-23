//! High-level multi-target variable icon font [`Compiler`] API and plan builder.

use crate::CodepointsLoader;
use crate::error::{Error, Result};
use crate::files::{Files, at};
use crate::ir_source::InMemoryGlyphSpec;
use crate::manifest::{
    SourceConfig, TargetConfig, is_blank_path, project_glyphs, resolve_target_projection,
};
use crate::nam::{CodepointMap, is_alias_excluded};
use crate::outline::CurveMode;
use crate::pipeline::{self, BuildPlan, FontTargetSpec};
use crate::space::{FontSpace, parse_axis_mappings, parse_manual_rules};
use crate::split_glyph_base;
use fontdrasil::types::GlyphName;
use fontdrasil::util::component_cycles;
use glyphs_reader::{FileReader, Font, StdFileReader};
use regex::RegexSet;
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
/// the source is loaded and synthesized once.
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
    /// (defaults to [`CodepointMap::load_nam`]).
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

    fn load_manifests(&self) -> Result<Vec<SourceConfig>> {
        if self.inputs.is_empty() {
            return Err(Error::InvalidConfig(
                "No manifest config files provided".into(),
            ));
        }
        let manifests: Vec<SourceConfig> = self
            .inputs
            .iter()
            .map(|p| SourceConfig::load_with(p, &Files(self.files)))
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

    fn compile_impl<O>(&self, output_dir: Option<&Path>, mut on_font: O) -> Result<()>
    where
        O: FnMut(BuiltFont) -> Result<()>,
    {
        let manifests = self.load_manifests()?;
        let selected = self.resolve_selected_targets(&manifests)?;
        validate_unique_selected_outputs(&manifests, selected.as_ref())?;

        let matching_manifests: Vec<&SourceConfig> = manifests
            .iter()
            .filter(|manifest| {
                manifest
                    .targets
                    .keys()
                    .any(|id| selected.as_ref().is_none_or(|s| s.contains(id.as_str())))
            })
            .collect();
        if matching_manifests.is_empty() {
            return Ok(());
        }

        let shared_override_codepoints = match (
            self.options.codepoints.as_ref(),
            self.options.codepoints_path.as_deref(),
        ) {
            (None, Some(path)) => Some(match self.codepoints_loader {
                Some(load) => load(path, self.files)?,
                None => CodepointMap::load_nam(path, self.files)?,
            }),
            _ => None,
        };
        let override_codepoints = self
            .options
            .codepoints
            .as_deref()
            .or(shared_override_codepoints.as_ref());

        for manifest in matching_manifests {
            let source_path = self.options.source.as_deref().unwrap_or(&manifest.source);
            let source = load_font(source_path, &Files(self.files))?;
            let plan = build_plan_for_manifest(
                &source,
                manifest,
                selected.as_ref(),
                &self.options,
                override_codepoints,
                output_dir,
                self.files,
                self.codepoints_loader,
            )?;
            pipeline::compile_plan_streaming(&source, plan, self.options.curve_mode, &mut on_font)?;
        }
        Ok(())
    }

    fn resolve_selected_targets(
        &self,
        manifests: &[SourceConfig],
    ) -> Result<Option<HashSet<&str>>> {
        if self.options.targets.is_empty() {
            return Ok(None);
        }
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
        Ok(Some(
            self.options.targets.iter().map(String::as_str).collect(),
        ))
    }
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

fn validate_unique_selected_outputs(
    manifests: &[SourceConfig],
    selected: Option<&HashSet<&str>>,
) -> Result<()> {
    let mut seen: HashSet<&Path> = HashSet::new();
    let dup = manifests
        .iter()
        .flat_map(|m| m.targets.iter())
        .filter(|(id, _)| selected.is_none_or(|s| s.contains(id.as_str())))
        .map(|(_, t)| t.output.as_path())
        .find(|&out| !seen.insert(out));
    if let Some(dup) = dup {
        return Err(Error::InvalidConfig(format!(
            "Duplicate output path '{}' across selected targets",
            dup.display()
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_plan_for_manifest(
    source: &Font,
    manifest: &SourceConfig,
    selected: Option<&HashSet<&str>>,
    opts: &CompileOptions,
    override_codepoints: Option<&CodepointMap>,
    output_dir: Option<&Path>,
    files: &(dyn FileReader + Sync),
    codepoints_loader: Option<&CodepointsLoader>,
) -> Result<BuildPlan> {
    let manual_rules = manifest
        .rules
        .as_ref()
        .map(|r| parse_manual_rules(&r.manual))
        .transpose()?
        .unwrap_or_default();
    let space = FontSpace {
        elided_fallback_name: manifest.elided_fallback_name.clone(),
        axes: manifest.axes.clone(),
        sources: Vec::new(),
        instances: Vec::new(),
        mappings: parse_axis_mappings(&manifest.mappings)?,
        rules: manual_rules,
    };

    let loaded_codepoints = if override_codepoints.is_some() {
        None
    } else if let Some(p) = manifest.codepoints.as_deref() {
        Some(match codepoints_loader {
            Some(load) => load(p, files)?,
            None => CodepointMap::load_nam(p, files)?,
        })
    } else {
        None
    };
    let raw_codepoints = override_codepoints.or(loaded_codepoints.as_ref());
    let shared_merged_codepoints = raw_codepoints.and_then(|base| {
        let lig = manifest.ligatures.as_ref()?;
        if lig.aliases.is_empty() {
            return None;
        }
        let mut merged = base.clone();
        let removed = merged.merge_aliases(
            lig.aliases.iter().map(|(a, t)| (a.as_str(), t.as_str())),
            |t| source.glyphs.contains_key(t),
        );
        Some((merged, removed))
    });
    let ctx = TargetPlanContext {
        source,
        manifest,
        raw_codepoints,
        shared_merged_codepoints: shared_merged_codepoints.as_ref(),
        output_dir,
    };

    let targets = manifest
        .targets
        .iter()
        .filter(|(id, _)| selected.is_none_or(|s| s.contains(id.as_str())))
        .map(|(id, target)| ctx.build_target_spec(id, target))
        .collect::<Result<Vec<_>>>()?;

    let auto_rules = manifest
        .rules
        .as_ref()
        .map(|r| r.auto.clone())
        .unwrap_or_default();

    Ok(BuildPlan {
        space,
        parallel_fonts: opts.parallel_fonts,
        ligatures: manifest.ligatures.clone(),
        auto_rules,
        targets,
    })
}

struct TargetPlanContext<'a> {
    source: &'a Font,
    manifest: &'a SourceConfig,
    raw_codepoints: Option<&'a CodepointMap>,
    shared_merged_codepoints: Option<&'a (CodepointMap, HashSet<String>)>,
    output_dir: Option<&'a Path>,
}

struct ResolvedCodepoints<'a> {
    map: Cow<'a, CodepointMap>,
    removed_aliases: Option<Cow<'a, HashSet<String>>>,
}

impl TargetPlanContext<'_> {
    fn resolve_codepoints(
        &self,
        excluded: &HashSet<&str>,
        exclude_regex: Option<&RegexSet>,
        has_renames_or_siblings: bool,
        exported_names: &HashSet<&str>,
    ) -> Option<ResolvedCodepoints<'_>> {
        let base = self.raw_codepoints?;
        let Some(lig) = self
            .manifest
            .ligatures
            .as_ref()
            .filter(|l| !l.aliases.is_empty())
        else {
            return Some(ResolvedCodepoints {
                map: Cow::Borrowed(base),
                removed_aliases: None,
            });
        };
        if excluded.is_empty()
            && exclude_regex.is_none()
            && !has_renames_or_siblings
            && let Some((shared, removed)) = self.shared_merged_codepoints
        {
            return Some(ResolvedCodepoints {
                map: Cow::Borrowed(shared),
                removed_aliases: Some(Cow::Borrowed(removed)),
            });
        }
        let mut merged = base.clone();
        let removed = merged.merge_aliases(
            lig.aliases
                .iter()
                .filter(|(alias, _)| !is_alias_excluded(alias, excluded, exclude_regex))
                .map(|(a, t)| (a.as_str(), t.as_str())),
            |t| exported_names.contains(t),
        );
        Some(ResolvedCodepoints {
            map: Cow::Owned(merged),
            removed_aliases: Some(Cow::Owned(removed)),
        })
    }

    fn build_target_spec(&self, id: &str, target: &TargetConfig) -> Result<FontTargetSpec> {
        let projection = resolve_target_projection(target, &self.manifest.presets);
        let projected = project_glyphs(&self.source.glyph_order, &projection)?;
        let has_aliases = self
            .manifest
            .ligatures
            .as_ref()
            .is_some_and(|l| !l.aliases.is_empty());
        let exclude_regex = (has_aliases && !projection.exclude.is_empty())
            .then(|| {
                RegexSet::new(&projection.exclude)
                    .map_err(|e| Error::InvalidConfig(format!("Invalid regex in 'exclude': {e}")))
            })
            .transpose()?;
        let has_renames_or_siblings =
            !projection.rename.is_empty() || !projection.exclude_siblings.is_empty();
        let exported_names: HashSet<&str> = if has_aliases && self.raw_codepoints.is_some() {
            projected.iter().map(|g| g.export_name.as_ref()).collect()
        } else {
            HashSet::new()
        };
        let merged_codepoints = self.resolve_codepoints(
            &projection.exclude_glyphs,
            exclude_regex.as_ref(),
            has_renames_or_siblings,
            &exported_names,
        );
        let excluded_glyphs: HashSet<String> = projection
            .exclude_glyphs
            .iter()
            .map(|&s| s.to_owned())
            .collect();
        let glyphs = projected
            .into_iter()
            .map(|g| InMemoryGlyphSpec {
                codepoints: resolve_target_codepoints(
                    &g.export_name,
                    g.source_name,
                    self.source,
                    merged_codepoints.as_ref().map(|c| c.map.as_ref()),
                    merged_codepoints
                        .as_ref()
                        .and_then(|c| c.removed_aliases.as_deref()),
                ),
                glyph_name: GlyphName::from(g.export_name.as_ref()),
                orig_glyph_idx: g.source_idx,
                export: true,
            })
            .collect();

        Ok(FontTargetSpec {
            label: id.to_owned(),
            output_path: join_output_path(self.output_dir, &target.output),
            drop_axes: target.drop_axes.clone(),
            glyphs,
            excluded_glyphs,
            exclude_regex,
            family_name: target
                .family_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        })
    }
}

fn join_output_path(output_dir: Option<&Path>, rel: &Path) -> PathBuf {
    match output_dir {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(rel),
        _ => rel.to_path_buf(),
    }
}

fn resolve_target_codepoints(
    export_name: &str,
    source_name: &str,
    source: &Font,
    external: Option<&CodepointMap>,
    removed_aliases: Option<&HashSet<String>>,
) -> HashSet<u32> {
    if split_glyph_base(export_name).1.is_some() {
        if external.is_some() {
            return HashSet::new();
        }
        return source
            .glyphs
            .get(source_name)
            .map(|g| g.unicode.iter().copied().collect())
            .unwrap_or_default();
    }
    if let Some(codes) = external.and_then(|m| m.get(export_name)) {
        return codes.iter().copied().collect();
    }
    if removed_aliases.is_some_and(|removed| removed.contains(export_name)) {
        return HashSet::new();
    }
    source
        .glyphs
        .get(export_name)
        .filter(|g| !g.unicode.is_empty())
        .or_else(|| source.glyphs.get(source_name))
        .map(|g| g.unicode.iter().copied().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_font() -> Font {
        let plist = r#"{
.formatVersion = 3;
axes = ({ name = Fill; tag = FILL; }, { name = Weight; tag = wght; });
familyName = "Tiny Icons";
fontMaster = (
  { axesValues = (0, 80); id = "M_REG"; name = Regular; },
  { axesValues = (0, 126); id = "M_BOLD"; name = Bold; }
);
glyphs = (
  { glyphname = ".notdef"; layers = ({ layerId = "M_REG"; width = 960; }, { layerId = "M_BOLD"; width = 960; }); },
  { glyphname = "home"; unicode = 59530; layers = ({ layerId = "M_REG"; width = 960; }, { layerId = "M_BOLD"; width = 960; }); },
  { glyphname = "home.fill"; layers = ({ layerId = "M_REG"; width = 960; }, { layerId = "M_BOLD"; width = 960; }); }
);
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}"#;
        Font::load_from_string(plist).expect("parse tiny font")
    }

    #[test]
    fn removed_alias_does_not_fall_back_to_source_unicode() {
        let mut cp = CodepointMap::new();
        cp.insert("home", 0xE88A).unwrap();
        let removed = cp.merge_aliases([("home", "home.fill")], |_| true);
        assert!(removed.contains("home"));
        let resolved =
            resolve_target_codepoints("home", "home", &tiny_font(), Some(&cp), Some(&removed));
        assert!(resolved.is_empty());
    }
}
