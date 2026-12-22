//! Declarative JSON source manifest schema, validation, and path resolution.

mod projection;

pub(crate) use projection::{compile_projection, resolve_target_projection};

use crate::error::{Error, Result};
use crate::features::{LigatureConfig, VariationRuleConfig};
use crate::fileio::FileProvider;
use crate::postprocess::normalize_for_postscript;
use crate::space::{AxisConfig, AxisMappingConfig};
use indexmap::IndexMap;
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// Conditional per-base sibling exclusion rule: if a base glyph (`<base>.*`) has any surviving
/// alternate matching `when_present`, drops all alternates of that same base matching `exclude`.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SiblingExclusion {
    /// Regex matching a preferred alternate glyph name that triggers exclusion for its base.
    pub when_present: String,
    /// Regex matching lower-priority sibling alternate glyph names to drop for triggered bases.
    pub exclude: String,
}

/// Reusable glyph-projection preset referenced by targets via `TargetConfig::preset`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TargetPreset {
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub exclude_glyphs: Vec<String>,
    #[serde(default)]
    pub rename: IndexMap<String, String>,
    #[serde(default)]
    pub exclude_siblings: Vec<SiblingExclusion>,
}

/// One named output target inside a [`SourceConfig`] manifest — either a compiled variable font
/// or a first-class `clone_of` rename clone of another target in the same manifest.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TargetConfig {
    /// Relative output `.ttf` path under `output_dir` (e.g. `"MyIcons[wght].ttf"`).
    pub output: PathBuf,
    /// Optional target ID in the same manifest to clone directly from compiled bytes (rewriting
    /// family/PostScript `name` records without re-running `fontc`).
    #[serde(default)]
    pub clone_of: Option<String>,
    /// Optional preset name from `SourceConfig::presets`.
    #[serde(default)]
    pub preset: Option<String>,
    /// Optional family-name override written to OpenType `name` records (required for `clone_of`).
    #[serde(default)]
    pub family_name: Option<String>,
    /// Axis tags to pin to default and drop before compiling this target (e.g. `["ROND"]`).
    #[serde(default)]
    pub drop_axes: Vec<String>,
    /// Regex patterns matching glyph names to exclude (appended after preset).
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Exact base/full glyph names and ligature aliases to exclude (appended after preset).
    #[serde(default)]
    pub exclude_glyphs: Vec<String>,
    /// Ordered `regex -> replacement` rename rules (prepended ahead of preset so target-specific
    /// style swaps win on export-name collision).
    #[serde(default)]
    pub rename: IndexMap<String, String>,
    /// Conditional per-base sibling exclusion rules (appended after preset).
    #[serde(default)]
    pub exclude_siblings: Vec<SiblingExclusion>,
}

impl TargetConfig {
    fn has_non_clone_overrides(&self) -> bool {
        self.preset.is_some()
            || !self.drop_axes.is_empty()
            || !self.exclude.is_empty()
            || !self.exclude_glyphs.is_empty()
            || !self.rename.is_empty()
            || !self.exclude_siblings.is_empty()
    }
}

/// Unified declarative manifest for one `.glyphspackage` (or `.glyphs`) source and all output
/// variable fonts (and rename clones) built from it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceConfig {
    /// Path to the input `.glyphspackage` directory or `.glyphs` file (relative to this manifest).
    pub source: PathBuf,
    /// Optional path to a codepoints file (`.nam` by default; relative to this manifest).
    #[serde(default)]
    pub codepoints: Option<PathBuf>,
    /// Optional `STAT` elided fallback name (e.g. `"Regular"`).
    #[serde(default)]
    pub elided_fallback_name: Option<String>,
    /// Variable axes (`fvar` ranges, optional `avar` v1 piecewise maps, and `STAT` labels).
    #[serde(default)]
    pub axes: Vec<AxisConfig>,
    /// Multi-axis coordinate mappings synthesized into intermediate masters.
    #[serde(default)]
    pub mappings: Vec<AxisMappingConfig>,
    /// Optional OpenType `rclt` feature variation rules (manual + auto suffix rules).
    #[serde(default)]
    pub rules: Option<VariationRuleConfig>,
    /// Optional ligature (`rlig`) feature configuration.
    #[serde(default)]
    pub ligatures: Option<LigatureConfig>,
    /// Reusable glyph-projection presets shared across targets.
    #[serde(default)]
    pub presets: IndexMap<String, TargetPreset>,
    /// Named output targets built from this source.
    pub targets: IndexMap<String, TargetConfig>,
}

impl SourceConfig {
    /// Loads and validates a [`SourceConfig`] manifest from `path` via `files`, resolving
    /// manifest-relative `source` and `codepoints` paths.
    pub(crate) fn load_with(path: &Path, files: &dyn FileProvider) -> Result<Self> {
        let text = files.read_to_string(path).map_err(|e| Error::io(path, e))?;
        let parsed: Self = serde_json::from_str(&text).map_err(|source| Error::Json {
            path: path.to_path_buf(),
            source,
        })?;

        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let cfg = Self {
            source: resolve_non_empty(base_dir, parsed.source),
            codepoints: parsed.codepoints.map(|cp| resolve_non_empty(base_dir, cp)),
            ..parsed
        };
        cfg.validate(path)?;
        Ok(cfg)
    }

    fn validate(&self, path: &Path) -> Result<()> {
        if is_blank_path(&self.source) {
            return Err(Error::InvalidConfig(format!(
                "Manifest {} must specify a non-empty 'source' path",
                path.display()
            )));
        }
        if let Some(cp) = self.codepoints.as_deref()
            && is_blank_path(cp)
        {
            return Err(Error::InvalidConfig(format!(
                "Manifest {} specifies an empty 'codepoints' path",
                path.display()
            )));
        }
        if self.targets.is_empty() {
            return Err(Error::InvalidConfig(format!(
                "Manifest {} defines no targets",
                path.display()
            )));
        }

        let mut seen_outputs: HashSet<&Path> = HashSet::with_capacity(self.targets.len());
        for (id, target) in &self.targets {
            if id.trim().is_empty() {
                return Err(Error::InvalidConfig(format!(
                    "Manifest {} defines an empty target ID",
                    path.display()
                )));
            }
            let rel_out = validate_relative_output_path(&target.output)?;
            if !seen_outputs.insert(rel_out) {
                return Err(Error::InvalidConfig(format!(
                    "Duplicate output path '{}' in manifest {}",
                    rel_out.display(),
                    path.display()
                )));
            }
            self.validate_target(id, target, path)?;
        }
        Ok(())
    }

    fn validate_target(&self, id: &str, target: &TargetConfig, path: &Path) -> Result<()> {
        if let Some(base_id) = target.clone_of.as_deref() {
            let Some(base) = self.targets.get(base_id) else {
                return Err(Error::InvalidConfig(format!(
                    "Target '{id}' sets clone_of='{base_id}', which does not exist in {}",
                    path.display()
                )));
            };
            if base_id == id {
                return Err(Error::InvalidConfig(format!(
                    "Target '{id}' cannot clone_of itself"
                )));
            }
            if base.clone_of.is_some() {
                return Err(Error::InvalidConfig(format!(
                    "Target '{id}' cannot clone_of '{base_id}', which is itself a clone"
                )));
            }
            let family_name = target
                .family_name
                .as_deref()
                .map(str::trim)
                .unwrap_or_default();
            if family_name.is_empty() {
                return Err(Error::InvalidConfig(format!(
                    "Clone target '{id}' must specify a non-empty 'family_name'"
                )));
            }
            if normalize_for_postscript(family_name).is_empty() {
                return Err(Error::InvalidConfig(format!(
                    "Clone target '{id}' family_name '{family_name}' must contain at least one \
                     valid PostScript name character"
                )));
            }
            if target.has_non_clone_overrides() {
                return Err(Error::InvalidConfig(format!(
                    "Clone target '{id}' cannot specify preset, drop_axes, or glyph filters"
                )));
            }
        } else if let Some(preset_name) = target.preset.as_deref()
            && !self.presets.contains_key(preset_name)
        {
            return Err(Error::InvalidConfig(format!(
                "Target '{id}' references unknown preset '{preset_name}' in {}",
                path.display()
            )));
        }
        Ok(())
    }
}

/// Validates that a manifest output path is relative, non-empty, contains only normal path
/// components (no `..`, `.`, root, trailing `/`, empty or whitespace-only segments, backslashes,
/// or NUL bytes), and is valid UTF-8.
fn validate_relative_output_path(raw: &Path) -> Result<&Path> {
    let valid = raw.to_str().is_some_and(|s| {
        !s.trim().is_empty()
            && !s.contains(['\\', '\0'])
            && !s.starts_with('/')
            && !s.ends_with('/')
            && s.split('/')
                .all(|seg| !seg.trim().is_empty() && seg != "." && seg != "..")
    }) && !raw.is_absolute()
        && raw.components().all(|c| matches!(c, Component::Normal(_)))
        && raw.file_name().and_then(|n| n.to_str()).is_some();
    if !valid {
        return Err(Error::InvalidConfig(format!(
            "Unsafe relative output path '{}'",
            raw.display()
        )));
    }
    Ok(raw)
}

pub(crate) fn is_blank_path(path: &Path) -> bool {
    path.to_str().is_some_and(|s| s.trim().is_empty())
}

fn resolve_non_empty(base_dir: &Path, target: PathBuf) -> PathBuf {
    if is_blank_path(&target) {
        return target;
    }
    if target.is_absolute() {
        normalize_path(&target)
    } else {
        normalize_path(&base_dir.join(&target))
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let out = path.components().fold(PathBuf::new(), |mut out, comp| {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(comp),
            },
            other => out.push(other),
        }
        out
    });
    if out.as_os_str().is_empty() && !path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fileio::StdFileProvider;

    #[test]
    fn manifest_validation_rejects_bad_paths_clones_presets_and_duplicate_outputs() {
        assert!(validate_relative_output_path(Path::new("OUT/MyIcons[wght].ttf")).is_ok());
        assert!(validate_relative_output_path(Path::new("../escape.ttf")).is_err());
        assert!(validate_relative_output_path(Path::new("/abs/file.ttf")).is_err());
        assert!(validate_relative_output_path(Path::new(r"sub\file.ttf")).is_err());
        assert!(validate_relative_output_path(Path::new("")).is_err());
        assert!(validate_relative_output_path(Path::new("   ")).is_err());
        assert!(validate_relative_output_path(Path::new("a/./b.ttf")).is_err());
        assert!(validate_relative_output_path(Path::new("a/b.ttf/.")).is_err());
        assert!(validate_relative_output_path(Path::new("a/b.ttf/")).is_err());
        assert!(validate_relative_output_path(Path::new("a//b.ttf")).is_err());
        assert!(validate_relative_output_path(Path::new("a/ /b.ttf")).is_err());
        assert!(validate_relative_output_path(Path::new("a/\t/b.ttf")).is_err());
        assert!(validate_relative_output_path(Path::new(" /b.ttf")).is_err());
        assert!(validate_relative_output_path(Path::new("a/   ")).is_err());
        assert!(validate_relative_output_path(Path::new("a/\0b.ttf")).is_err());
        assert!(validate_relative_output_path(Path::new("a/b.ttf\0")).is_err());

        assert_eq!(normalize_path(Path::new(".")), PathBuf::from("."));
        assert_eq!(normalize_path(Path::new("a/..")), PathBuf::from("."));
        assert_eq!(normalize_path(Path::new("/../a")), PathBuf::from("/a"));

        let tmp = tempfile::tempdir().unwrap();
        let cases = [
            (
                "dup.json",
                r#"{"source":"a.glyphs","targets":{"a":{"output":"OUT/Same.ttf"},"b":{"output":"OUT/Same.ttf"}}}"#,
            ),
            (
                "clone_chain.json",
                r#"{"source":"a.glyphs","targets":{"a":{"output":"OUT/A.ttf"},"b":{"clone_of":"a","family_name":"B","output":"OUT/B.ttf"},"c":{"clone_of":"b","family_name":"C","output":"OUT/C.ttf"}}}"#,
            ),
            (
                "bad_preset.json",
                r#"{"source":"a.glyphs","targets":{"a":{"preset":"missing","output":"OUT/A.ttf"}}}"#,
            ),
            (
                "empty_source.json",
                r#"{"source":"","targets":{"a":{"output":"OUT/A.ttf"}}}"#,
            ),
            (
                "blank_source.json",
                r#"{"source":"   ","targets":{"a":{"output":"OUT/A.ttf"}}}"#,
            ),
            (
                "empty_codepoints.json",
                r#"{"source":"a.glyphs","codepoints":"","targets":{"a":{"output":"OUT/A.ttf"}}}"#,
            ),
            (
                "blank_codepoints.json",
                r#"{"source":"a.glyphs","codepoints":"   ","targets":{"a":{"output":"OUT/A.ttf"}}}"#,
            ),
            (
                "clone_empty_preset.json",
                r#"{"source":"a.glyphs","targets":{"a":{"output":"OUT/A.ttf"},"b":{"clone_of":"a","family_name":"B","preset":"","output":"OUT/B.ttf"}}}"#,
            ),
            (
                "clone_empty_ps_delims.json",
                r#"{"source":"a.glyphs","targets":{"a":{"output":"OUT/A.ttf"},"b":{"clone_of":"a","family_name":" () ","output":"OUT/B.ttf"}}}"#,
            ),
            (
                "clone_empty_ps_non_ascii.json",
                r#"{"source":"a.glyphs","targets":{"a":{"output":"OUT/A.ttf"},"b":{"clone_of":"a","family_name":"日本語","output":"OUT/B.ttf"}}}"#,
            ),
        ];
        for (name, body) in cases {
            let p = tmp.path().join(name);
            std::fs::write(&p, body).unwrap();
            assert!(
                SourceConfig::load_with(&p, &StdFileProvider).is_err(),
                "expected err: {name}"
            );
        }
    }
}
