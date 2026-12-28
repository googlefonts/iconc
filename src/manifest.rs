//! JSON manifest schema.

use crate::{Error, Result};
use fontdrasil::coords::{CoordConverter, DesignCoord, UserCoord};
use fontdrasil::types::Tag;
use glyphs_reader::FileReader;
use indexmap::IndexMap;
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// Fonts to build from one Glyphs source.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    /// `.glyphspackage` or `.glyphs` source, relative to the manifest.
    pub source: PathBuf,
    /// Codepoints file, relative to the manifest. Icons it does not list keep the source's.
    pub codepoints: Option<PathBuf>,
    /// Synthesize unhinted `gasp` and `prep` tables when the source has no `gasp` table.
    #[serde(default = "default_true")]
    pub unhinted: bool,
    /// OpenType GSUB feature and `languagesystem` tags.
    #[serde(default)]
    pub features: FeaturesConfig,
    /// Every axis of the source.
    pub axes: IndexMap<Tag, AxisConfig>,
    /// Extra masters by name, drawn from another place in the design space.
    #[serde(default)]
    pub mappings: IndexMap<String, Mapping>,
    #[serde(default)]
    pub rules: Rules,
    /// Other names of an icon: `alias -> icon`.
    #[serde(default)]
    pub aliases: IndexMap<String, String>,
    /// Glyph filters by name, for targets to share.
    #[serde(default)]
    pub presets: IndexMap<String, GlyphFilter>,
    pub targets: IndexMap<String, Target>,
}

fn default_true() -> bool {
    true
}

/// OpenType GSUB feature and `languagesystem` tags.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FeaturesConfig {
    /// Feature tag for generated icon ligatures (default: `rlig`).
    pub ligatures: Tag,
    /// Feature tag for axis-dependent substitution rules (default: `rclt`).
    pub rules: Tag,
    /// `(script, language)` pairs emitted as `languagesystem` statements.
    pub languagesystems: Vec<(Tag, Tag)>,
}

impl Default for FeaturesConfig {
    fn default() -> Self {
        Self {
            ligatures: Tag::new(b"rlig"),
            rules: Tag::new(b"rclt"),
            languagesystems: vec![
                (Tag::new(b"DFLT"), Tag::new(b"dflt")),
                (Tag::new(b"latn"), Tag::new(b"dflt")),
            ],
        }
    }
}

impl FeaturesConfig {
    fn validate(&self) -> std::result::Result<(), String> {
        validate_fea_tag(self.ligatures, "features.ligatures")?;
        validate_fea_tag(self.rules, "features.rules")?;
        if self.languagesystems.is_empty() {
            return Err("'features.languagesystems' must not be empty".to_owned());
        }
        for &(script, language) in &self.languagesystems {
            validate_fea_tag(script, "features.languagesystems script")?;
            validate_fea_tag(language, "features.languagesystems language")?;
        }
        Ok(())
    }
}

fn validate_fea_tag(tag: Tag, field: &str) -> std::result::Result<(), String> {
    let text = tag.to_string();
    let trimmed = text.trim_end_matches(' ');
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(format!("invalid OpenType tag '{tag}' in '{field}'"));
    }
    Ok(())
}

/// An axis, in user space.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AxisConfig {
    pub min: f64,
    pub default: f64,
    pub max: f64,
    /// Whether the axis is hidden in user interfaces (`fvar` `HIDDEN_AXIS`).
    #[serde(default)]
    pub hidden: bool,
    /// `[user, design]` pairs (`avar`). Omitted when the source uses user space values.
    #[serde(default)]
    pub map: Vec<(f64, f64)>,
    /// `STAT` labels. The one at the axis default is elidable unless `elidable` is set.
    #[serde(default)]
    pub stat: Vec<StatLabel>,
}

impl AxisConfig {
    /// Checks the axis, and returns the converter for its map.
    pub(crate) fn converter(&self, tag: Tag) -> Result<CoordConverter> {
        let invalid = |reason: String| Error::InvalidConfig(format!("axis '{tag}': {reason}"));
        let [min, default, max] = [self.min, self.default, self.max].map(UserCoord::new);
        if !(min <= default && default <= max) {
            return Err(invalid("expected min <= default <= max".to_owned()));
        }
        let is_outside = |value: f64| value < self.min || value > self.max;
        let label =
            (self.stat.iter()).find(|l| is_outside(l.value) || l.linked.is_some_and(is_outside));
        if let Some(label) = label {
            return Err(invalid(format!(
                "'{}' in 'stat' is not in range",
                label.name
            )));
        }
        if self.map.is_empty() {
            return Ok(CoordConverter::unmapped(min, default, max));
        }
        let map: Vec<_> = (self.map.iter())
            .map(|&(user, design)| (UserCoord::new(user), DesignCoord::new(design)))
            .collect();
        let find = |coord| map.iter().position(|(user, _)| *user == coord);
        let (Some(_), Some(default_idx), Some(_)) = (find(min), find(default), find(max)) else {
            return Err(invalid("'map' must have min, default and max".to_owned()));
        };
        CoordConverter::new(map, default_idx).map_err(|e| invalid(e.to_string()))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StatLabel {
    pub name: String,
    pub value: f64,
    /// Value of the style-linked label, such as 700 for Regular.
    pub linked: Option<f64>,
    /// Whether the label can be elided in style names. Defaults to `value == axis.default`.
    pub elidable: Option<bool>,
    /// Whether this label is an older sibling in `STAT`.
    #[serde(default)]
    pub older_sibling: bool,
}

/// Places the drawing found at `output` at `input`, both in design space.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Mapping {
    /// Omitted axes are at their default.
    #[serde(rename = "in")]
    pub input: IndexMap<Tag, f64>,
    /// Omitted axes are where `in` has them.
    #[serde(rename = "out")]
    pub output: IndexMap<Tag, f64>,
}

/// `rclt` substitutions that depend on the user-space axis location.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Rules {
    /// Rules for single icons by name. They replace the automatic rules of these icons.
    pub manual: IndexMap<String, ManualRule>,
    /// Rules for all icons that have a variant. The first match wins.
    pub auto: Vec<AutoRule>,
}

/// `[min, max]` of each axis in user space, where `null` leaves a side open.
pub(crate) type Conditions = IndexMap<Tag, (Option<f64>, Option<f64>)>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManualRule {
    #[serde(rename = "if")]
    pub conditions: Conditions,
    /// `glyph -> replacement`
    pub sub: IndexMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AutoRule {
    #[serde(rename = "if")]
    pub conditions: Conditions,
    /// Variant that replaces its icon (e.g. `"fill"` replaces `home` with `home.fill`).
    pub variant: String,
    /// Optional sibling variant that the icon must also have for this rule to apply.
    pub requires: Option<String>,
}

/// One output font.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    /// Font file, relative to the output directory.
    pub output: PathBuf,
    /// Replaces the source's family name.
    pub family_name: Option<String>,
    /// Axes to fix at their default.
    #[serde(default)]
    pub drop_axes: Vec<Tag>,
    /// Shared filter to apply in addition to `glyphs`.
    pub preset: Option<String>,
    #[serde(default)]
    pub glyphs: GlyphFilter,
}

/// Which glyphs of the source a font contains, and under which names.
///
/// A variant is what follows the first `.` of a glyph name. `round` stands for `home.round` and
/// also for everything that extends it with a `-`, such as `home.round-fill`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct GlyphFilter {
    /// Icons to leave out with all their variants, and aliases to leave out.
    pub exclude_glyphs: HashSet<String>,
    /// Aliases that give their icon a codepoint without a ligature.
    pub codepoint_only_aliases: HashSet<String>,
    /// Variants to leave out.
    pub exclude_variants: Vec<String>,
    /// `variant -> better variant`: leave out the first where an icon has both.
    pub superseded_variants: IndexMap<String, String>,
    /// Variants that take the place of their icon: `home.round` becomes `home`, and
    /// `home.round-fill` becomes `home.fill`. The first that an icon has wins.
    pub promote_variants: Vec<String>,
}

impl Manifest {
    pub(crate) fn load(path: &Path, files: &impl FileReader) -> Result<Self> {
        let invalid =
            |message: String| Error::InvalidConfig(format!("{}: {message}", path.display()));
        let mut manifest: Self = serde_json::from_str(&files.read_to_string(path)?)
            .map_err(|e| invalid(e.to_string()))?;
        manifest.validate().map_err(invalid)?;
        let dir = path.parent().unwrap_or(Path::new(""));
        manifest.source = resolve(dir, &manifest.source);
        manifest.codepoints = manifest.codepoints.map(|path| resolve(dir, &path));
        Ok(manifest)
    }

    fn validate(&self) -> std::result::Result<(), String> {
        self.features.validate()?;
        for (&tag, axis) in &self.axes {
            axis.converter(tag).map_err(|e| e.to_string())?;
        }
        if let Some(tag) = self.unknown_axis() {
            return Err(format!("'{tag}' is not in 'axes'"));
        }
        if let Some(preset) = self.unknown_preset() {
            return Err(format!("'{preset}' is not in 'presets'"));
        }
        for (tag, &(min, max)) in self.conditions().flatten() {
            let AxisConfig {
                min: from, max: to, ..
            } = self.axes[tag];
            let limits: Vec<f64> = [min, max].into_iter().flatten().collect();
            if limits.is_empty()
                || !limits.is_sorted()
                || limits.iter().any(|limit| !(from..=to).contains(limit))
            {
                return Err(format!(
                    "a rule needs limits for '{tag}' from {from} to {to}, got {}",
                    serde_json::json!([min, max])
                ));
            }
        }
        for (name, target) in &self.targets {
            let mut parts = target.output.components();
            if target.output.file_name().is_none()
                || !parts.all(|p| matches!(p, Component::Normal(_)))
            {
                return Err(format!(
                    "the output of '{name}' is not in the output directory"
                ));
            }
        }
        Ok(())
    }

    /// The conditions of all rules.
    fn conditions(&self) -> impl Iterator<Item = &Conditions> {
        (self.rules.manual.values().map(|rule| &rule.conditions))
            .chain(self.rules.auto.iter().map(|rule| &rule.conditions))
    }

    fn unknown_axis(&self) -> Option<Tag> {
        let conditions = self.conditions();
        (conditions.flat_map(IndexMap::keys))
            .chain(self.mappings.values().flat_map(|m| m.input.keys()))
            .chain(self.mappings.values().flat_map(|m| m.output.keys()))
            .chain(self.targets.values().flat_map(|target| &target.drop_axes))
            .find(|tag| !self.axes.contains_key(*tag))
            .copied()
    }

    fn unknown_preset(&self) -> Option<&str> {
        (self.targets.values())
            .filter_map(|target| target.preset.as_deref())
            .find(|preset| !self.presets.contains_key(*preset))
    }
}

/// Joins two paths, resolving `..` here because virtual file systems may not.
fn resolve(dir: &Path, path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for part in dir.join(path).components() {
        let parent = resolved.components().next_back();
        if part == Component::ParentDir && matches!(parent, Some(Component::Normal(_))) {
            resolved.pop();
        } else {
            resolved.push(part);
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Memory, manifest_json};
    use serde_json::{Value, json};

    fn load(changes: Value) -> Result<Manifest> {
        let files = Memory::new([("icons.json", manifest_json(changes).to_string())]);
        Manifest::load(Path::new("icons.json"), &files)
    }

    #[test]
    fn reports_names_and_constraints_that_are_invalid() {
        for (changes, message) in [
            (json!({ "colour": 1 }), "unknown field `colour`"),
            (
                json!({ "mappings": { "Large": { "in": { "opsz": 48 }, "out": {} } } }),
                "'opsz' is not in 'axes'",
            ),
            (
                json!({ "rules": { "auto": [{ "if": { "opsz": [40, null] }, "variant": "large" }] } }),
                "'opsz' is not in 'axes'",
            ),
            (
                json!({ "rules": { "auto": [{ "if": { "FILL": [null, null] }, "variant": "fill" }] } }),
                "a rule needs limits for 'FILL' from 0 to 1, got [null,null]",
            ),
            (
                json!({ "rules": { "auto": [{ "if": { "FILL": [0.9, 0.1] }, "variant": "fill" }] } }),
                "a rule needs limits for 'FILL' from 0 to 1, got [0.9,0.1]",
            ),
            (
                json!({ "rules": { "manual": { "old": { "if": { "FILL": [99, null] }, "sub": {} } } } }),
                "a rule needs limits for 'FILL' from 0 to 1, got [99.0,null]",
            ),
            (
                json!({ "targets": { "icons": { "output": "Icons.ttf", "drop_axes": ["ROND"] } } }),
                "'ROND' is not in 'axes'",
            ),
            (
                json!({ "targets": { "icons": { "output": "Icons.ttf", "preset": "small" } } }),
                "'small' is not in 'presets'",
            ),
            (
                json!({ "axes": { "FILL": { "min": 0, "default": 2, "max": 1 } } }),
                "axis 'FILL': expected min <= default",
            ),
            (
                json!({ "axes": { "FILL": { "min": 0, "default": 0, "max": 1, "map": [[0, 0], [0.5, 100]] } } }),
                "axis 'FILL': 'map' must have min, default and max",
            ),
            (
                json!({ "axes": { "FILL": { "min": 0, "default": 0, "max": 1, "stat": [{ "name": "Full", "value": 0, "linked": 100 }] } } }),
                "axis 'FILL': 'Full' in 'stat' is not in range",
            ),
            (
                json!({ "features": { "ligatures": "ab;}" } }),
                "invalid OpenType tag 'ab;}' in 'features.ligatures'",
            ),
            (json!({ "features": { "rules": "a b" } }), "Invalid byte"),
            (
                json!({ "features": { "rules": "toolong" } }),
                "Invalid length",
            ),
            (
                json!({ "features": { "languagesystems": [] } }),
                "'features.languagesystems' must not be empty",
            ),
            (
                json!({ "features": { "languagesystems": [["DFLT", "d;lt"]] } }),
                "invalid OpenType tag 'd;lt' in 'features.languagesystems language'",
            ),
        ] {
            let error = load(changes).unwrap_err().to_string();
            assert!(error.contains(message), "{error}");
        }
        let default = load(json!({})).unwrap();
        assert!(default.unhinted);
        assert_eq!(default.features.ligatures, Tag::new(b"rlig"));
        assert_eq!(default.features.rules, Tag::new(b"rclt"));
        assert_eq!(
            default.features.languagesystems,
            [
                (Tag::new(b"DFLT"), Tag::new(b"dflt")),
                (Tag::new(b"latn"), Tag::new(b"dflt")),
            ]
        );
        assert!(!default.axes[&Tag::new(b"wght")].hidden);
        assert_eq!(default.axes[&Tag::new(b"wght")].stat[0].elidable, None);
        assert!(!default.axes[&Tag::new(b"wght")].stat[0].older_sibling);
    }

    #[test]
    fn rejects_unsafe_target_output_paths() {
        for bad in ["", "/abs/Icons.ttf", "../escape.ttf", "a/../b.ttf", "a/.."] {
            let error = load(json!({ "targets": { "icons": { "output": bad } } }))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("the output of 'icons' is not in the output directory"),
                "{bad:?}: {error}"
            );
        }
    }

    #[test]
    fn resolves_paths_relative_to_the_manifest() {
        for (dir, path, expected) in [
            ("a/b", "c.nam", "a/b/c.nam"),
            ("a/b", "../../c.nam", "c.nam"),
            ("a", "../../c.nam", "../c.nam"),
            ("", "c.nam", "c.nam"),
            ("a/b", "/c.nam", "/c.nam"),
        ] {
            assert_eq!(
                resolve(Path::new(dir), Path::new(path)),
                Path::new(expected)
            );
        }
    }
}
