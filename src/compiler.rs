//! High-level multi-target variable icon font [`Compiler`] API and plan builder.

use crate::CodepointsLoader;
use crate::error::{Error, Result};
use crate::features::LigatureConfig;
use crate::fileio::{FileProvider, StdFileProvider, load_glyphs_font_with};
use crate::ir_source::InMemoryGlyphSpec;
use crate::manifest::{
    SourceConfig, TargetConfig, compile_projection, is_blank_path, resolve_target_projection,
};
use crate::nam::{CodepointMap, is_alias_excluded};
use crate::pipeline::{self, BuildPlan, CloneTargetSpec, FontTargetSpec};
use crate::space::{FontSpace, parse_axis_mappings, parse_manual_rules};
use crate::split_glyph_base;
use crate::tt_convert::CurveMode;
use fontdrasil::types::GlyphName;
use glyphs_reader::Font;
use regex::RegexSet;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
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
    pub clone_of: Option<String>,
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
/// Each manifest groups all output variable fonts and `clone_of` rename clones sharing a single
/// `.glyphspackage` source so the source is loaded and synthesized once.
pub struct Compiler<'a> {
    inputs: Vec<PathBuf>,
    options: CompileOptions,
    files: &'a dyn FileProvider,
    codepoints_loader: Option<&'a CodepointsLoader>,
}

impl<'a> Compiler<'a> {
    /// Creates a compiler for `inputs` using [`StdFileProvider`] and default [`CompileOptions`].
    #[must_use]
    pub fn new(inputs: impl IntoIterator<Item = impl Into<PathBuf>>) -> Self {
        static DEFAULT_FILES: StdFileProvider = StdFileProvider;
        Self {
            inputs: inputs.into_iter().map(Into::into).collect(),
            options: CompileOptions::default(),
            files: &DEFAULT_FILES,
            codepoints_loader: None,
        }
    }

    /// Applies runtime overrides (`targets`, `source`, `codepoints`, `curve_mode`, etc.).
    #[must_use]
    pub fn with_options(self, options: CompileOptions) -> Self {
        Self { options, ..self }
    }

    /// Overrides the filesystem provider (e.g. a virtual or remote filesystem).
    #[must_use]
    pub fn with_file_provider(self, files: &'a dyn FileProvider) -> Self {
        Self { files, ..self }
    }

    /// Overrides the parser used for manifest or [`CompileOptions::codepoints_path`] files
    /// (defaults to [`CodepointMap::load_nam`]).
    #[must_use]
    pub fn with_codepoints_loader(self, loader: &'a CodepointsLoader) -> Self {
        Self {
            codepoints_loader: Some(loader),
            ..self
        }
    }

    /// Lists all targets declared across the input manifest(s) without loading any font sources.
    ///
    /// # Errors
    /// Returns [`Error::InvalidConfig`], [`Error::Io`], or [`Error::Json`] if any input manifest
    /// cannot be read, parsed, or validated.
    pub fn list_targets(&self) -> Result<Vec<TargetInfo>> {
        let manifests = self.load_manifests()?;
        Ok(manifests
            .iter()
            .flat_map(|manifest| {
                let source_path = self.options.source.as_deref().unwrap_or(&manifest.source);
                manifest.targets.iter().map(move |(id, target)| TargetInfo {
                    id: id.clone(),
                    output: target.output.clone(),
                    clone_of: target.clone_of.clone(),
                    source: source_path.to_path_buf(),
                })
            })
            .collect())
    }

    /// Compiles selected targets purely in memory, streaming each [`BuiltFont`] (with relative
    /// `output_path`) to `on_font` on the calling thread with zero disk writes.
    ///
    /// # Errors
    /// Returns an [`Error`] if manifest/source loading, validation, synthesis, `fontc`
    /// compilation, post-processing, or `on_font` fails.
    pub fn compile_streaming<F>(&self, on_font: F) -> Result<()>
    where
        F: FnMut(BuiltFont) -> Result<()>,
    {
        self.compile_impl(None, on_font)
    }

    /// Compiles selected targets purely in memory and returns the resulting [`BuiltFont`]s sorted
    /// by `output_path`.
    ///
    /// # Errors
    /// Returns an [`Error`] if manifest/source loading, validation, synthesis, `fontc`
    /// compilation, or post-processing fails.
    pub fn compile(&self) -> Result<Vec<BuiltFont>> {
        let mut built = Vec::new();
        self.compile_streaming(|font| {
            built.push(font);
            Ok(())
        })?;
        built.sort_by(|a, b| a.output_path.cmp(&b.output_path));
        Ok(built)
    }

    /// Compiles selected targets and streams each `.ttf` straight under `output_dir` via the
    /// configured [`FileProvider`], returning the written output paths sorted ascending.
    ///
    /// # Errors
    /// Returns [`Error::InvalidConfig`] if `output_dir` is blank, [`Error::Io`] if writing output
    /// files fails, or any compilation error from [`Compiler::compile_streaming`].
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
                self.files
                    .create_dir_all(parent)
                    .map_err(|e| Error::io(parent, e))?;
            }
            self.files
                .write(&font.output_path, &font.bytes)
                .map_err(|e| Error::io(&font.output_path, e))?;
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
            .map(|p| SourceConfig::load_with(p, self.files))
            .collect::<Result<_>>()?;
        if let Some(src) = self.options.source.as_deref()
            && is_blank_path(src)
        {
            return Err(Error::InvalidConfig(
                "--source override path must not be empty".into(),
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
        if let Some(cp) = self.options.codepoints_path.as_deref()
            && is_blank_path(cp)
        {
            return Err(Error::InvalidConfig(
                "--codepoints override path must not be empty".into(),
            ));
        }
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
            (None, Some(path)) => Some(Arc::new(match self.codepoints_loader {
                Some(load) => load(path, self.files)?,
                None => CodepointMap::load_nam(path, self.files)?,
            })),
            _ => None,
        };
        let override_codepoints = self
            .options
            .codepoints
            .as_ref()
            .or(shared_override_codepoints.as_ref());

        for manifest in matching_manifests {
            let source_path = self.options.source.as_deref().unwrap_or(&manifest.source);
            let source = load_glyphs_font_with(source_path, self.files)?;
            let plan = self.build_plan_for_manifest(
                &source,
                manifest,
                selected.as_ref(),
                override_codepoints,
                output_dir,
            )?;
            pipeline::compile_plan_streaming(source, plan, self.options.curve_mode, &mut on_font)?;
        }
        Ok(())
    }

    fn build_plan_for_manifest(
        &self,
        source: &Font,
        manifest: &SourceConfig,
        selected: Option<&HashSet<&str>>,
        override_codepoints: Option<&Arc<CodepointMap>>,
        output_dir: Option<&Path>,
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

        let mut clones_by_base = collect_clones_by_base(manifest, selected, output_dir);
        let loaded_codepoints = self.load_manifest_codepoints(manifest, override_codepoints)?;
        let raw_codepoints_arc = override_codepoints.or(loaded_codepoints.as_ref());
        let raw_codepoints = raw_codepoints_arc.map(Arc::as_ref);
        let selected_targets: Vec<(&str, &TargetConfig, bool, Vec<CloneTargetSpec>)> = manifest
            .targets
            .iter()
            .filter(|(_, target)| target.clone_of.is_none())
            .filter_map(|(id, target)| {
                let emit_base = selected.is_none_or(|s| s.contains(id.as_str()));
                let clones = clones_by_base.remove(id.as_str()).unwrap_or_default();
                (emit_base || !clones.is_empty()).then_some((
                    id.as_str(),
                    target,
                    emit_base,
                    clones,
                ))
            })
            .collect();
        let shared_merged_codepoints =
            build_shared_merged_codepoints(source, manifest, raw_codepoints, &selected_targets);
        let ctx = TargetPlanContext {
            source,
            manifest,
            raw_codepoints,
            shared_merged_codepoints: shared_merged_codepoints.as_ref(),
            output_dir,
        };

        let targets = selected_targets
            .into_iter()
            .map(|(id, target, emit_base, clones)| {
                ctx.build_target_spec(id, target, emit_base, clones)
            })
            .collect::<Result<Vec<_>>>()?;

        let auto_rules = manifest
            .rules
            .as_ref()
            .map(|r| r.auto.clone())
            .unwrap_or_default();
        let deferred_codepoints = raw_codepoints_arc
            .filter(|_| targets.iter().any(|t| t.defer_alias_merge))
            .cloned();

        Ok(BuildPlan {
            space,
            parallel_fonts: self.options.parallel_fonts,
            ligatures: manifest.ligatures.clone(),
            raw_codepoints: deferred_codepoints,
            auto_rules,
            targets,
        })
    }

    fn load_manifest_codepoints(
        &self,
        manifest: &SourceConfig,
        override_codepoints: Option<&Arc<CodepointMap>>,
    ) -> Result<Option<Arc<CodepointMap>>> {
        if override_codepoints.is_some() {
            return Ok(None);
        }
        let Some(path) = manifest.codepoints.as_deref() else {
            return Ok(None);
        };
        let map = match self.codepoints_loader {
            Some(load) => load(path, self.files)?,
            None => CodepointMap::load_nam(path, self.files)?,
        };
        Ok(Some(Arc::new(map)))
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

fn collect_clones_by_base<'a>(
    manifest: &'a SourceConfig,
    selected: Option<&HashSet<&str>>,
    output_dir: Option<&Path>,
) -> HashMap<&'a str, Vec<CloneTargetSpec>> {
    let mut clones_by_base: HashMap<&'a str, Vec<CloneTargetSpec>> = HashMap::new();
    for (id, target) in &manifest.targets {
        if let Some(base_id) = target.clone_of.as_deref()
            && selected.is_none_or(|s| s.contains(id.as_str()))
        {
            clones_by_base
                .entry(base_id)
                .or_default()
                .push(CloneTargetSpec {
                    label: id.clone(),
                    output_path: join_output_path(output_dir, &target.output),
                    family_name: target
                        .family_name
                        .as_deref()
                        .unwrap_or_default()
                        .trim()
                        .to_owned(),
                });
        }
    }
    clones_by_base
}

fn build_shared_merged_codepoints(
    source: &Font,
    manifest: &SourceConfig,
    raw_codepoints: Option<&CodepointMap>,
    selected_targets: &[(&str, &TargetConfig, bool, Vec<CloneTargetSpec>)],
) -> Option<(CodepointMap, HashSet<String>)> {
    let needs_shared = selected_targets.iter().any(|(_, target, _, _)| {
        let proj = resolve_target_projection(target, &manifest.presets);
        target.drop_axes.is_empty()
            && proj.exclude.is_empty()
            && proj.exclude_glyphs.is_empty()
            && proj.rename.is_empty()
            && proj.exclude_siblings.is_empty()
    });
    if !needs_shared {
        return None;
    }
    let base = raw_codepoints?;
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
    fn resolve_codepoints<'g, I>(
        &self,
        excluded: &HashSet<&str>,
        exclude_regex: Option<&RegexSet>,
        has_renames_or_siblings: bool,
        export_names: impl FnOnce() -> I,
    ) -> Option<ResolvedCodepoints<'_>>
    where
        I: IntoIterator<Item = &'g str>,
    {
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
        let (merged, removed) =
            merge_target_aliases(base, lig, excluded, exclude_regex, export_names());
        Some(ResolvedCodepoints {
            map: Cow::Owned(merged),
            removed_aliases: Some(Cow::Owned(removed)),
        })
    }

    fn build_target_spec(
        &self,
        id: &str,
        target: &TargetConfig,
        emit_base: bool,
        clones: Vec<CloneTargetSpec>,
    ) -> Result<FontTargetSpec> {
        let projection = resolve_target_projection(target, &self.manifest.presets);
        let compiled = compile_projection(&projection)?;
        let projected = compiled.project(&self.source.glyph_order)?;
        let has_aliases = self
            .manifest
            .ligatures
            .as_ref()
            .is_some_and(|l| !l.aliases.is_empty());
        let exclude_regex = has_aliases.then(|| compiled.into_exclude_set()).flatten();
        let has_renames_or_siblings =
            !projection.rename.is_empty() || !projection.exclude_siblings.is_empty();
        let defer_alias_merge =
            !target.drop_axes.is_empty() && has_aliases && self.raw_codepoints.is_some();
        let merged_codepoints = if defer_alias_merge {
            None
        } else {
            self.resolve_codepoints(
                &projection.exclude_glyphs,
                exclude_regex.as_ref(),
                has_renames_or_siblings,
                || projected.iter().map(|g| g.export_name.as_ref()),
            )
        };
        let external = merged_codepoints
            .as_ref()
            .map(|c| c.map.as_ref())
            .or(self.raw_codepoints);
        let removed_aliases = merged_codepoints
            .as_ref()
            .and_then(|c| c.removed_aliases.as_deref());
        let excluded_glyphs: HashSet<String> = projection
            .exclude_glyphs
            .iter()
            .map(|&s| s.to_owned())
            .collect();
        let glyphs = projected
            .iter()
            .map(|g| InMemoryGlyphSpec {
                codepoints: resolve_target_codepoints(
                    g.export_name.as_ref(),
                    g.source_name,
                    self.source,
                    self.raw_codepoints,
                    external,
                    removed_aliases,
                ),
                glyph_name: GlyphName::from(g.export_name.as_ref()),
                orig_glyph_idx: g.source_idx,
                export: true,
            })
            .collect();

        Ok(FontTargetSpec {
            label: id.to_owned(),
            output_path: join_output_path(self.output_dir, &target.output),
            emit_base,
            drop_axes: target.drop_axes.clone(),
            glyphs,
            defer_alias_merge,
            excluded_glyphs,
            exclude_regex,
            family_name: target
                .family_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            clones,
        })
    }
}

fn join_output_path(output_dir: Option<&Path>, rel: &Path) -> PathBuf {
    match output_dir {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(rel),
        _ => rel.to_path_buf(),
    }
}

/// Clones `base` and merges non-excluded `ligatures.aliases` whose normalized terminal target
/// matches a surviving glyph in `export_names`, returning the merged map and removed alias keys.
pub(crate) fn merge_target_aliases<'g>(
    base: &CodepointMap,
    ligatures: &LigatureConfig,
    excluded: &HashSet<&str>,
    exclude_regex: Option<&RegexSet>,
    export_names: impl IntoIterator<Item = &'g str>,
) -> (CodepointMap, HashSet<String>) {
    let exported: HashSet<&str> = export_names.into_iter().collect();
    let mut merged = base.clone();
    let removed = merged.merge_aliases(
        ligatures
            .aliases
            .iter()
            .filter(|(alias, _)| !is_alias_excluded(alias, excluded, exclude_regex))
            .map(|(a, t)| (a.as_str(), t.as_str())),
        |t| exported.contains(t),
    );
    (merged, removed)
}

/// Resolves the final Unicode codepoints for a projected glyph by exact stored name (combining
/// `.nam` overrides, alias merges — retaining source unicodes when the canonical glyph was omitted
/// from `raw_external` — `removed_aliases` suppression, and source fallback).
pub(crate) fn resolve_target_codepoints(
    export_name: &str,
    source_name: &str,
    source: &Font,
    raw_external: Option<&CodepointMap>,
    external: Option<&CodepointMap>,
    removed_aliases: Option<&HashSet<String>>,
) -> Vec<u32> {
    if split_glyph_base(export_name).1.is_some() {
        if external.is_some() || raw_external.is_some() {
            return Vec::new();
        }
        return source
            .glyphs
            .get(source_name)
            .map(|g| sorted_unique_codepoints(g.unicode.iter().copied()))
            .unwrap_or_default();
    }
    if let Some(ext) = external
        && let Some(codes) = ext.get_raw(export_name)
    {
        let mut out = codes.to_vec();
        if raw_external
            .is_some_and(|raw| !std::ptr::eq(raw, ext) && raw.get_raw(export_name).is_none())
        {
            out.extend(source_fallback_codepoints(export_name, source_name, source));
            out.sort_unstable();
            out.dedup();
        }
        return out;
    }
    if removed_aliases.is_some_and(|removed| removed.contains(export_name)) {
        return Vec::new();
    }
    source_fallback_codepoints(export_name, source_name, source)
}

fn source_fallback_codepoints(export_name: &str, source_name: &str, source: &Font) -> Vec<u32> {
    source
        .glyphs
        .get(export_name)
        .filter(|g| !g.unicode.is_empty())
        .or_else(|| source.glyphs.get(source_name))
        .map(|g| sorted_unique_codepoints(g.unicode.iter().copied()))
        .unwrap_or_default()
}

fn sorted_unique_codepoints(iter: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let mut cps: Vec<u32> = iter.into_iter().collect();
    cps.sort_unstable();
    cps.dedup();
    cps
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
    fn build_plan_selects_clone_without_emitting_base() {
        let manifest: SourceConfig = serde_json::from_str(
            r#"{
  "source": "tiny.glyphs",
  "axes": [
    { "tag": "FILL", "name": "Fill", "min": 0, "default": 0, "max": 1, "map": [[0, 0], [1, 100]] },
    { "tag": "wght", "name": "Weight", "min": 400, "default": 400, "max": 700, "map": [[400, 80], [700, 126]] }
  ],
  "targets": {
    "base": { "output": "OUT/Base.ttf" },
    "alias": { "clone_of": "base", "family_name": "Alias Icons", "output": "OUT/Alias.ttf" }
  }
}"#,
        )
        .unwrap();
        let selected = HashSet::from(["alias"]);
        let plan = Compiler::new(Vec::<PathBuf>::new())
            .build_plan_for_manifest(&tiny_font(), &manifest, Some(&selected), None, None)
            .unwrap();
        assert_eq!(plan.targets.len(), 1);
        assert!(!plan.targets[0].emit_base);
        assert_eq!(plan.targets[0].clones.len(), 1);
        assert_eq!(plan.targets[0].clones[0].label, "alias");
        assert_eq!(plan.targets[0].clones[0].family_name, "Alias Icons");
    }

    #[test]
    fn removed_alias_does_not_fall_back_to_source_unicode() {
        let mut cp = CodepointMap::new();
        cp.insert("home", 0xE88A).unwrap();
        let raw = cp.clone();
        let removed = cp.merge_aliases([("home", "home.fill")], |_| true);
        assert!(removed.contains("home"));
        let resolved = resolve_target_codepoints(
            "home",
            "home",
            &tiny_font(),
            Some(&raw),
            Some(&cp),
            Some(&removed),
        );
        assert!(resolved.is_empty());
    }

    #[test]
    fn unlisted_canonical_glyph_keeps_source_unicodes_with_merged_alias() {
        let font = tiny_font();
        let mut merged = CodepointMap::new();
        merged.insert("house", 0xE001).unwrap();
        merged.insert("dup_house", 0xE88A).unwrap();
        let raw = merged.clone();
        let removed = merged.merge_aliases([("house", "home"), ("dup_house", "home")], |_| true);
        let resolved = resolve_target_codepoints(
            "home",
            "home",
            &font,
            Some(&raw),
            Some(&merged),
            Some(&removed),
        );
        assert_eq!(resolved, vec![0xE001, 0xE88A]);

        // When `home` is explicitly listed in `.nam`, its source unicode is overridden as usual.
        let mut listed = CodepointMap::new();
        listed.insert("home", 0xE111).unwrap();
        listed.insert("house", 0xE001).unwrap();
        let raw_listed = listed.clone();
        let removed_listed = listed.merge_aliases([("house", "home")], |_| true);
        let resolved_listed = resolve_target_codepoints(
            "home",
            "home",
            &font,
            Some(&raw_listed),
            Some(&listed),
            Some(&removed_listed),
        );
        assert_eq!(resolved_listed, vec![0xE001, 0xE111]);
    }

    #[test]
    fn codepoint_lookup_matches_exact_normalized_glyph_name() {
        let plist = r#"{
.formatVersion = 3;
axes = ({ name = Fill; tag = FILL; }, { name = Weight; tag = wght; });
familyName = "Digit Icons";
fontMaster = (
  { axesValues = (0, 80); id = "M_REG"; name = Regular; },
  { axesValues = (0, 126); id = "M_BOLD"; name = Bold; }
);
glyphs = (
  { glyphname = ".notdef"; layers = ({ layerId = "M_REG"; width = 960; }, { layerId = "M_BOLD"; width = 960; }); },
  { glyphname = "home"; unicode = 59530; layers = ({ layerId = "M_REG"; width = 960; }, { layerId = "M_BOLD"; width = 960; }); },
  { glyphname = "_10k"; unicode = 59728; layers = ({ layerId = "M_REG"; width = 960; }, { layerId = "M_BOLD"; width = 960; }); },
  { glyphname = "10k"; unicode = 59733; layers = ({ layerId = "M_REG"; width = 960; }, { layerId = "M_BOLD"; width = 960; }); },
  { glyphname = "1"; unicode = 49; layers = ({ layerId = "M_REG"; width = 960; }, { layerId = "M_BOLD"; width = 960; }); }
);
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}"#;
        let font = Font::load_from_string(plist).expect("parse digit font");
        let mut raw = CodepointMap::new();
        raw.insert("10k", 0xE951).unwrap();
        raw.insert("_1", 0xE001).unwrap();

        assert_eq!(
            resolve_target_codepoints("_10k", "_10k", &font, Some(&raw), Some(&raw), None),
            vec![0xE951]
        );
        // Unprefixed `10k` and single-byte `1` do not match `_10k`/`_1` in `.nam` or `removed`.
        assert_eq!(
            resolve_target_codepoints("10k", "10k", &font, Some(&raw), Some(&raw), None),
            vec![0xE955]
        );
        assert_eq!(
            resolve_target_codepoints("1", "1", &font, Some(&raw), Some(&raw), None),
            vec![0x0031]
        );
        let mut merged = raw.clone();
        let removed = merged.merge_aliases([("10k", "home")], |_| true);
        assert!(
            resolve_target_codepoints(
                "_10k",
                "_10k",
                &font,
                Some(&raw),
                Some(&merged),
                Some(&removed)
            )
            .is_empty()
        );
        assert_eq!(
            resolve_target_codepoints(
                "10k",
                "10k",
                &font,
                Some(&raw),
                Some(&merged),
                Some(&removed)
            ),
            vec![0xE955]
        );
    }

    #[test]
    fn list_targets_allows_blank_codepoints_path_while_compile_rejects_it() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = tmp.path().join("m.json");
        std::fs::write(
            &manifest,
            r#"{"source":"missing.glyphs","targets":{"a":{"output":"OUT/A.ttf"}}}"#,
        )
        .unwrap();

        for blank in ["", "   "] {
            let listed = Compiler::new([manifest.clone()])
                .with_options(CompileOptions {
                    codepoints_path: Some(PathBuf::from(blank)),
                    ..CompileOptions::default()
                })
                .list_targets()
                .expect("list_targets must ignore blank codepoints_path");
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].id, "a");

            let err = Compiler::new([manifest.clone()])
                .with_options(CompileOptions {
                    codepoints_path: Some(PathBuf::from(blank)),
                    ..CompileOptions::default()
                })
                .compile()
                .expect_err("compile must reject blank codepoints_path");
            assert!(err.to_string().contains("--codepoints"), "got: {err}");
        }

        let src_err = Compiler::new([manifest])
            .with_options(CompileOptions {
                source: Some(PathBuf::from("   ")),
                ..CompileOptions::default()
            })
            .list_targets()
            .expect_err("list_targets must still reject blank source");
        assert!(src_err.to_string().contains("--source"), "got: {src_err}");
    }

    #[test]
    fn build_plan_defers_alias_merge_only_when_drop_axes_applies() {
        let mut raw = CodepointMap::new();
        raw.insert("house", 0xE001).unwrap();
        let raw = Arc::new(raw);
        let manifest: SourceConfig = serde_json::from_str(
            r#"{
  "source": "tiny.glyphs",
  "axes": [
    { "tag": "FILL", "name": "Fill", "min": 0, "default": 0, "max": 1, "map": [[0, 0], [1, 100]] },
    { "tag": "wght", "name": "Weight", "min": 400, "default": 400, "max": 700, "map": [[400, 80], [700, 126]] }
  ],
  "ligatures": { "aliases": { "house": "home" } },
  "targets": {
    "full": { "output": "OUT/Full.ttf" },
    "nofill": { "output": "OUT/NoFill.ttf", "drop_axes": ["FILL"] }
  }
}"#,
        )
        .unwrap();
        let plan = Compiler::new(Vec::<PathBuf>::new())
            .build_plan_for_manifest(&tiny_font(), &manifest, None, Some(&raw), None)
            .unwrap();
        assert!(!plan.targets[0].defer_alias_merge);
        assert!(plan.targets[1].defer_alias_merge);
        assert!(plan.raw_codepoints.is_some());
        let nofill_home = plan.targets[1]
            .glyphs
            .iter()
            .find(|g| g.glyph_name.as_str() == "home")
            .unwrap();
        assert_eq!(nofill_home.codepoints, vec![0xE88A]);
    }
}
