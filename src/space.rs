//! Tag-keyed variable axis space model and `fontdrasil`/`fontir` conversion helpers.

use crate::error::{Error, Result};
use font_types::Tag;
use fontdrasil::coords::{CoordConverter, DesignCoord, DesignLocation, UserCoord};
use fontdrasil::types::{Axes, Axis as IrAxis, GlyphName};
use fontir::error::Error as IrError;
use fontir::ir::{Condition, ConditionSet, Rule as IrRule, Substitution, VariableFeature};
use glyphs_reader::{Axis as GlyphsAxis, Font, FontMaster, InstanceType};
use indexmap::IndexMap;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

/// Axis value label for the OpenType `STAT` table.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StatLabelConfig {
    pub name: String,
    pub value: f64,
    #[serde(default)]
    pub linked: Option<f64>,
    #[serde(default)]
    pub elidable: bool,
}

/// Variable axis definition (`fvar` range, optional `avar` v1 piecewise `[user, design]` map,
/// and `STAT` axis value labels).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AxisConfig {
    /// 1–4 character OpenType axis tag (e.g. `"wght"`, `"FILL"`, `"ROND"`).
    pub tag: String,
    /// Human-readable UI axis name (e.g. `"Weight"`, `"Optical Size"`).
    pub name: String,
    pub min: f64,
    pub default: f64,
    pub max: f64,
    /// Optional `[user_value, design_value]` piecewise linear axis mapping.
    #[serde(default)]
    pub map: Vec<[f64; 2]>,
    /// Optional `STAT` axis value labels.
    #[serde(default)]
    pub stat: Vec<StatLabelConfig>,
}

/// Multi-axis coordinate mapping (used for master synthesis), keyed by 1–4 char axis tag.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AxisMappingConfig {
    #[serde(default)]
    pub name: Option<String>,
    /// Input design-space coordinates keyed by 1–4 char axis tag (e.g. `{"opsz": 48, "wght": 28}`).
    #[serde(rename = "in")]
    pub input: IndexMap<String, f64>,
    /// Output design-space coordinates keyed by 1–4 char axis tag (e.g. `{"opsz": 31.2}`).
    #[serde(rename = "out")]
    pub output: IndexMap<String, f64>,
}

/// Manual OpenType feature variation rule (conditions keyed by 1–4 char axis tag -> `[min, max]`).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManualRuleConfig {
    #[serde(default)]
    pub name: Option<String>,
    /// Axis tag -> `[min, max]` bounds in design-space coordinates (either bound may be `null`).
    #[serde(rename = "if")]
    pub conditions: IndexMap<String, [Option<f64>; 2]>,
    /// Glyph substitution map (`from_glyph -> to_glyph`).
    pub sub: IndexMap<String, String>,
}

/// Authored or synthesized master entry referencing `pool_idx` in `MasterGlyphPool`.
#[derive(Clone, Debug)]
pub(crate) struct SourceLocation {
    pub pool_idx: usize,
    pub style_name: String,
    pub location: DesignLocation,
}

/// Named static instance location (`fvar` named instances).
#[derive(Clone, Debug)]
pub(crate) struct InstanceLocation {
    pub name: String,
    pub location: DesignLocation,
}

/// Compiled OpenType `rclt` feature variation rule keyed by axis [`Tag`].
#[derive(Clone, Debug)]
pub(crate) struct SpaceRule {
    pub conditions: Vec<(Tag, Option<f64>, Option<f64>)>,
    pub substitutions: Vec<(GlyphName, GlyphName)>,
}

/// Multi-axis coordinate mapping keyed by axis [`Tag`].
#[derive(Clone, Debug)]
pub(crate) struct SpaceMapping {
    pub name: String,
    pub input: DesignLocation,
    pub output: DesignLocation,
}

/// Internal Tag-keyed variable design space shared across `pipeline`, `synth`, `remove_axis`, and
/// `ir_source`.
#[derive(Clone, Debug, Default)]
pub(crate) struct FontSpace {
    pub elided_fallback_name: Option<String>,
    pub axes: Vec<AxisConfig>,
    pub sources: Vec<SourceLocation>,
    pub instances: Vec<InstanceLocation>,
    pub mappings: Vec<SpaceMapping>,
    pub rules: Vec<SpaceRule>,
}

/// Parses and validates a 1–4 character OpenType axis tag.
pub(crate) fn parse_tag(raw: &str) -> Result<Tag> {
    Tag::from_str(raw).map_err(|e| Error::InvalidConfig(format!("Invalid axis tag '{raw}': {e}")))
}

/// Validated rule condition: `(axis_tag, optional_min, optional_max)`.
pub(crate) type AxisCondition = (Tag, Option<f64>, Option<f64>);

/// Parses a JSON condition map (`axis_tag -> [min, max]`) into validated `Tag` conditions.
pub(crate) fn parse_conditions(
    raw: &IndexMap<String, [Option<f64>; 2]>,
) -> Result<Vec<AxisCondition>> {
    if raw.is_empty() {
        return Err(Error::InvalidConfig(
            "Rule condition map ('if') must not be empty".into(),
        ));
    }
    let mut seen: HashSet<Tag> = HashSet::with_capacity(raw.len());
    raw.iter()
        .map(|(tag_str, &[min, max])| {
            let tag = parse_tag(tag_str)?;
            if !seen.insert(tag) {
                return Err(Error::InvalidConfig(format!(
                    "Duplicate axis tag '{tag_str}' in rule condition ('if')"
                )));
            }
            if min.is_none() && max.is_none() {
                return Err(Error::InvalidConfig(format!(
                    "Rule condition for axis '{tag_str}' must specify min or max"
                )));
            }
            if let (Some(lo), Some(hi)) = (min, max)
                && lo > hi
            {
                return Err(Error::InvalidConfig(format!(
                    "Rule condition for axis '{tag_str}' has min ({lo}) > max ({hi})"
                )));
            }
            Ok((tag, min, max))
        })
        .collect()
}

/// Validates that every axis tag referenced in `rules` conditions exists in `axes`.
pub(crate) fn validate_rule_axes(rules: &[SpaceRule], axes: &[AxisConfig]) -> Result<()> {
    let known: HashSet<Tag> = axes
        .iter()
        .map(|axis| parse_tag(&axis.tag))
        .collect::<Result<_>>()?;
    for rule in rules {
        for &(tag, _, _) in &rule.conditions {
            if !known.contains(&tag) {
                return Err(Error::InvalidConfig(format!(
                    "Rule condition references unknown axis '{tag}'"
                )));
            }
        }
    }
    Ok(())
}

/// Validates that no surviving rule condition references a point axis (`min == max`), which
/// is stripped from `fvar` and would cause `fontbe` feature-variation compilation to panic.
pub(crate) fn validate_surviving_rule_axes(rules: &[SpaceRule], axes: &[AxisConfig]) -> Result<()> {
    let point_axes: HashSet<Tag> = axes
        .iter()
        .filter(|axis| axis.min == axis.max)
        .map(|axis| parse_tag(&axis.tag))
        .collect::<Result<_>>()?;
    if point_axes.is_empty() {
        return Ok(());
    }
    for rule in rules {
        for &(tag, _, _) in &rule.conditions {
            if point_axes.contains(&tag) {
                return Err(Error::InvalidConfig(format!(
                    "Rule condition references point axis '{tag}' (min == max)"
                )));
            }
        }
    }
    Ok(())
}

/// Validates axis range (`min <= default <= max`), finiteness, and optional piecewise `map`
/// bounds (`min <= u <= max`), required endpoints, duplicate-key consistency, and monotonicity.
pub(crate) fn validate_axis_config(axis: &AxisConfig) -> Result<()> {
    parse_tag(&axis.tag)?;
    if !axis.min.is_finite() || !axis.default.is_finite() || !axis.max.is_finite() {
        return Err(Error::InvalidConfig(format!(
            "Axis '{}' min/default/max must be finite numbers",
            axis.tag
        )));
    }
    if !(axis.min <= axis.default && axis.default <= axis.max) {
        return Err(Error::InvalidConfig(format!(
            "Axis '{}' must satisfy min ({}) <= default ({}) <= max ({})",
            axis.tag, axis.min, axis.default, axis.max
        )));
    }
    if axis.map.is_empty() {
        return Ok(());
    }
    let mut pairs: Vec<(f64, f64)> = Vec::with_capacity(axis.map.len());
    let (mut has_min, mut has_default, mut has_max) = (false, false, false);
    for &[raw_u, raw_d] in &axis.map {
        if !raw_u.is_finite() || !raw_d.is_finite() {
            return Err(Error::InvalidConfig(format!(
                "Axis '{}' map values must be finite numbers",
                axis.tag
            )));
        }
        let u = if raw_u == 0.0 { 0.0 } else { raw_u };
        let d = if raw_d == 0.0 { 0.0 } else { raw_d };
        if !(axis.min <= u && u <= axis.max) {
            return Err(Error::InvalidConfig(format!(
                "Axis '{}' map user value {u} is outside [min={}, max={}]",
                axis.tag, axis.min, axis.max
            )));
        }
        has_min |= u == axis.min;
        has_default |= u == axis.default;
        has_max |= u == axis.max;
        pairs.push((u, d));
    }
    if !(has_min && has_default && has_max) {
        return Err(Error::InvalidConfig(format!(
            "Axis '{}' map must include explicit entries for min ({}), default ({}), and max ({})",
            axis.tag, axis.min, axis.default, axis.max
        )));
    }
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    pairs.dedup();
    if pairs.windows(2).any(|w| w[0].0 == w[1].0) {
        return Err(Error::InvalidConfig(format!(
            "Axis '{}' map contains conflicting duplicate user coordinate",
            axis.tag
        )));
    }
    let non_decreasing = pairs.windows(2).all(|w| w[0].1 <= w[1].1);
    let non_increasing = pairs.windows(2).all(|w| w[0].1 >= w[1].1);
    if !non_decreasing && !non_increasing {
        return Err(Error::InvalidConfig(format!(
            "Axis '{}' map design coordinates must be monotonic",
            axis.tag
        )));
    }
    Ok(())
}

/// Parses a `ManualRuleConfig` list into [`SpaceRule`]s.
pub(crate) fn parse_manual_rules(manual: &[ManualRuleConfig]) -> Result<Vec<SpaceRule>> {
    manual
        .iter()
        .map(|rule| {
            let conditions =
                parse_conditions(&rule.conditions).map_err(|err| match &rule.name {
                    Some(name) if !name.trim().is_empty() => {
                        Error::InvalidConfig(format!("Manual rule '{name}': {err}"))
                    }
                    _ => err,
                })?;
            let substitutions = rule
                .sub
                .iter()
                .map(|(from, to)| (GlyphName::from(from.as_str()), GlyphName::from(to.as_str())))
                .collect();
            Ok(SpaceRule {
                conditions,
                substitutions,
            })
        })
        .collect()
}

/// Parses `AxisMappingConfig` entries into Tag-keyed [`SpaceMapping`]s.
pub(crate) fn parse_axis_mappings(raw: &[AxisMappingConfig]) -> Result<Vec<SpaceMapping>> {
    raw.iter()
        .enumerate()
        .map(|(idx, entry)| {
            let input = parse_tag_coords(&entry.input)?;
            let output = parse_tag_coords(&entry.output)?;
            let name = entry
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Synth_{idx}"));
            Ok(SpaceMapping {
                name,
                input,
                output,
            })
        })
        .collect()
}

/// Converts a slice of [`AxisConfig`]s to `fontdrasil::types::Axes`.
pub(crate) fn to_ir_axes(axes: &[AxisConfig]) -> std::result::Result<Axes, IrError> {
    axes.iter().map(to_ir_axis).collect()
}

/// Maps `axis.default` from user space to design space via [`to_ir_axis`].
pub(crate) fn axis_default_design_coord(axis: &AxisConfig) -> Result<f64> {
    validate_axis_config(axis)?;
    let ir_axis = to_ir_axis(axis)
        .map_err(|e| Error::InvalidConfig(format!("invalid axis '{}': {e}", axis.tag)))?;
    Ok(ir_axis.default.to_design(&ir_axis.converter).to_f64())
}

/// Converts [`SpaceRule`]s into `fontir::ir::VariableFeature` (`rclt`).
pub(crate) fn to_ir_variations(
    rules: &[SpaceRule],
    axes: &Axes,
) -> std::result::Result<Option<VariableFeature>, IrError> {
    if rules.is_empty() {
        return Ok(None);
    }
    let ir_rules = rules
        .iter()
        .map(|rule| {
            let cond_set = build_condition_set(&rule.conditions, axes)?;
            let substitutions = rule
                .substitutions
                .iter()
                .map(|(replace, with)| Substitution {
                    replace: replace.clone(),
                    with: with.clone(),
                })
                .collect();
            Ok(IrRule {
                conditions: vec![cond_set],
                substitutions,
            })
        })
        .collect::<std::result::Result<Vec<_>, IrError>>()?;

    Ok(Some(VariableFeature {
        features: vec![Tag::new(b"rclt")],
        rules: ir_rules,
    }))
}

/// Expands sparse `space.mappings` against `space.axes` (omitted `input` axes default to each
/// axis's default design coordinate; omitted `output` axes inherit from `input`), rejecting empty
/// `in`/`out` maps or references to unknown axes.
pub(crate) fn normalize_mappings_for_space(space: &mut FontSpace) -> Result<()> {
    if space.mappings.is_empty() {
        return Ok(());
    }
    let axis_defaults: IndexMap<Tag, f64> = space
        .axes
        .iter()
        .map(|axis| Ok((parse_tag(&axis.tag)?, axis_default_design_coord(axis)?)))
        .collect::<Result<_>>()?;

    space.mappings = std::mem::take(&mut space.mappings)
        .into_iter()
        .map(|entry| expand_mapping(entry, &axis_defaults))
        .collect::<Result<_>>()?;
    Ok(())
}

/// Populates `space.axes` (matching `source.axes` order and preserving configured ranges, maps,
/// and STAT labels), `space.sources` (in deterministic master-name order), and `space.instances`
/// from `source`. Returns `pool_idx -> source.masters[idx]`.
pub(crate) fn populate_space_from_source(
    space: &mut FontSpace,
    source: &Font,
) -> Result<Vec<usize>> {
    let (axes, axis_tags) = resolve_source_axes(std::mem::take(&mut space.axes), source)?;
    validate_rule_axes(&space.rules, &axes)?;
    space.axes = axes;

    let master_order = sorted_master_order(source);
    space.sources = master_order
        .iter()
        .enumerate()
        .map(|(pool_idx, &src_idx)| {
            let master = &source.masters[src_idx];
            SourceLocation {
                pool_idx,
                style_name: master.name.clone(),
                location: build_location(
                    &axis_tags,
                    master.axes_values.iter().map(|v| v.into_inner()),
                ),
            }
        })
        .collect();

    space.instances = source
        .instances
        .iter()
        .filter(|inst| inst.type_ == InstanceType::Single && !inst.axes_values.is_empty())
        .map(|inst| InstanceLocation {
            name: inst.name.clone(),
            location: build_location(&axis_tags, inst.axes_values.iter().map(|v| v.into_inner())),
        })
        .collect();

    Ok(master_order)
}

fn to_ir_axis(axis: &AxisConfig) -> std::result::Result<IrAxis, IrError> {
    let tag = Tag::from_str(&axis.tag).map_err(|cause| IrError::InvalidTag {
        raw_tag: axis.tag.clone(),
        cause,
    })?;
    let min = UserCoord::new(axis.min);
    let default = UserCoord::new(axis.default);
    let max = UserCoord::new(axis.max);
    let converter = build_coord_converter(tag, axis, min, default, max)?;
    Ok(IrAxis {
        name: axis.name.clone(),
        tag,
        hidden: false,
        min,
        default,
        max,
        converter,
        localized_names: HashMap::from([("en".to_owned(), axis.name.clone())]),
    })
}

fn build_coord_converter(
    tag: Tag,
    axis: &AxisConfig,
    min: UserCoord,
    default: UserCoord,
    max: UserCoord,
) -> std::result::Result<CoordConverter, IrError> {
    if axis.map.is_empty() {
        return Ok(CoordConverter::unmapped(min, default, max));
    }
    let examples: Vec<_> = axis
        .map
        .iter()
        .map(|&[u, d]| (UserCoord::new(u), DesignCoord::new(d)))
        .collect();
    let has_min_max =
        examples.iter().any(|(u, _)| *u == min) && examples.iter().any(|(u, _)| *u == max);
    let default_idx = examples
        .iter()
        .position(|(u, _)| *u == default)
        .filter(|_| has_min_max)
        .ok_or(IrError::MissingAxisMapping(tag))?;
    Ok(CoordConverter::new(examples, default_idx)?)
}

fn build_condition_set(
    conditions: &[(Tag, Option<f64>, Option<f64>)],
    axes: &Axes,
) -> std::result::Result<ConditionSet, IrError> {
    conditions
        .iter()
        .map(|&(tag, min, max)| {
            if !axes.contains(&tag) {
                return Err(IrError::UnknownEntry("axis", tag.to_string()));
            }
            Ok(Condition {
                axis: tag,
                min: min.map(DesignCoord::new),
                max: max.map(DesignCoord::new),
            })
        })
        .collect()
}

fn parse_tag_coords(raw: &IndexMap<String, f64>) -> Result<DesignLocation> {
    let mut seen: HashSet<Tag> = HashSet::with_capacity(raw.len());
    raw.iter()
        .map(|(k, &v)| {
            let tag = parse_tag(k)?;
            if !seen.insert(tag) {
                return Err(Error::InvalidConfig(format!(
                    "Duplicate axis tag '{k}' in axis mapping"
                )));
            }
            Ok((tag, DesignCoord::new(v)))
        })
        .collect()
}

fn expand_mapping(entry: SpaceMapping, axis_defaults: &IndexMap<Tag, f64>) -> Result<SpaceMapping> {
    if entry.input.is_empty() {
        return Err(Error::InvalidConfig(format!(
            "Axis mapping '{}' must have a non-empty 'in' map",
            entry.name
        )));
    }
    if entry.output.is_empty() {
        return Err(Error::InvalidConfig(format!(
            "Axis mapping '{}' must have a non-empty 'out' map",
            entry.name
        )));
    }
    if let Some((tag, _)) = entry
        .input
        .iter()
        .find(|(k, _)| !axis_defaults.contains_key(*k))
    {
        return Err(Error::InvalidConfig(format!(
            "Axis mapping '{}' references unknown axis '{tag}' in 'in'",
            entry.name
        )));
    }
    if let Some((tag, _)) = entry
        .output
        .iter()
        .find(|(k, _)| !axis_defaults.contains_key(*k))
    {
        return Err(Error::InvalidConfig(format!(
            "Axis mapping '{}' references unknown axis '{tag}' in 'out'",
            entry.name
        )));
    }
    let input: DesignLocation = axis_defaults
        .iter()
        .map(|(&tag, &default_val)| {
            (
                tag,
                entry
                    .input
                    .get(tag)
                    .unwrap_or_else(|| DesignCoord::new(default_val)),
            )
        })
        .collect();
    let output: DesignLocation = input
        .iter()
        .map(|(&tag, &in_val)| (tag, entry.output.get(tag).unwrap_or(in_val)))
        .collect();
    Ok(SpaceMapping {
        name: entry.name,
        input,
        output,
    })
}

fn resolve_source_axes(
    mut configured: Vec<AxisConfig>,
    source: &Font,
) -> Result<(Vec<AxisConfig>, Vec<Tag>)> {
    let mut seen_tags: HashSet<Tag> = HashSet::with_capacity(configured.len());
    for axis in &configured {
        validate_axis_config(axis)?;
        let tag = parse_tag(&axis.tag)?;
        if !seen_tags.insert(tag) {
            return Err(Error::InvalidConfig(format!(
                "Duplicate axis tag '{}' in manifest 'axes'",
                axis.tag
            )));
        }
    }

    let resolved: Vec<(AxisConfig, Tag)> = source
        .axes
        .iter()
        .enumerate()
        .map(|(axis_idx, src_axis)| {
            let src_tag = parse_tag(&src_axis.tag)?;
            let axis = match configured
                .iter()
                .position(|a| Tag::from_str(&a.tag).ok() == Some(src_tag))
            {
                Some(pos) => configured.remove(pos),
                None => infer_axis_from_masters(src_axis, &source.masters, axis_idx),
            };
            Ok((axis, src_tag))
        })
        .collect::<Result<_>>()?;

    if let Some(unknown) = configured.first() {
        return Err(Error::InvalidConfig(format!(
            "Unknown axis tag '{}' in manifest 'axes' (not present in source font)",
            unknown.tag
        )));
    }
    Ok(resolved.into_iter().unzip())
}

fn infer_axis_from_masters(
    src_axis: &GlyphsAxis,
    masters: &[FontMaster],
    axis_idx: usize,
) -> AxisConfig {
    let (min_v, max_v) = masters
        .iter()
        .filter_map(|m| m.axes_values.get(axis_idx).map(|v| v.into_inner()))
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(v), hi.max(v))
        });
    let (min, max) = if min_v.is_finite() && max_v.is_finite() {
        (min_v, max_v)
    } else {
        (0.0, 0.0)
    };
    AxisConfig {
        tag: src_axis.tag.clone(),
        name: src_axis.name.clone(),
        min,
        default: min,
        max,
        map: Vec::new(),
        stat: Vec::new(),
    }
}

fn sorted_master_order(source: &Font) -> Vec<usize> {
    let mut order: Vec<usize> = (0..source.masters.len()).collect();
    order.sort_by_cached_key(|&i| source.masters[i].name.replace(' ', ""));
    order
}

fn build_location(axis_tags: &[Tag], coords: impl IntoIterator<Item = f64>) -> DesignLocation {
    axis_tags
        .iter()
        .copied()
        .zip(
            coords
                .into_iter()
                .chain(std::iter::repeat(0.0))
                .map(DesignCoord::new),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_axis(
        tag: &str,
        name: &str,
        min: f64,
        default: f64,
        max: f64,
        map: Vec<[f64; 2]>,
    ) -> AxisConfig {
        AxisConfig {
            tag: tag.into(),
            name: name.into(),
            min,
            default,
            max,
            map,
            stat: Vec::new(),
        }
    }

    #[test]
    fn test_axis_default_design_coord_mapped_and_unmapped() {
        let mapped = sample_axis(
            "wght",
            "Weight",
            100.0,
            400.0,
            700.0,
            vec![[100.0, 28.0], [400.0, 80.0], [700.0, 126.0]],
        );
        assert_eq!(axis_default_design_coord(&mapped).unwrap(), 80.0);

        let point = sample_axis("opsz", "Optical Size", 24.0, 24.0, 24.0, Vec::new());
        assert_eq!(axis_default_design_coord(&point).unwrap(), 24.0);
    }

    #[test]
    fn test_axis_default_design_coord_rejects_invalid_mappings() {
        let missing_default = sample_axis(
            "wght",
            "Weight",
            100.0,
            400.0,
            700.0,
            vec![[100.0, 28.0], [700.0, 126.0]],
        );
        assert!(axis_default_design_coord(&missing_default).is_err());

        let missing_max = sample_axis(
            "wght",
            "Weight",
            100.0,
            400.0,
            700.0,
            vec![[100.0, 28.0], [400.0, 80.0]],
        );
        assert!(axis_default_design_coord(&missing_max).is_err());
    }

    #[test]
    fn test_to_ir_variations_emits_rclt() {
        let axes = to_ir_axes(&[sample_axis(
            "FILL",
            "Fill",
            0.0,
            0.0,
            1.0,
            vec![[0.0, 0.0], [1.0, 100.0]],
        )])
        .unwrap();
        let rules = vec![SpaceRule {
            conditions: vec![(Tag::new(b"FILL"), Some(99.0), None)],
            substitutions: vec![(GlyphName::from("home"), GlyphName::from("home.fill"))],
        }];
        let rclt = to_ir_variations(&rules, &axes).unwrap().unwrap();
        assert_eq!(rclt.features, vec![Tag::new(b"rclt")]);
        assert_eq!(rclt.rules.len(), 1);
    }

    #[test]
    fn test_normalize_mappings_expands_defaults_and_rejects_invalid() {
        let wght = Tag::new(b"wght");
        let opsz = Tag::new(b"opsz");
        let grad = Tag::new(b"GRAD");
        let loc = |pairs: &[(Tag, f64)]| -> DesignLocation {
            pairs
                .iter()
                .map(|&(t, v)| (t, DesignCoord::new(v)))
                .collect()
        };
        let base_axes = vec![
            sample_axis(
                "wght",
                "Weight",
                100.0,
                400.0,
                700.0,
                vec![[100.0, 28.0], [400.0, 80.0], [700.0, 126.0]],
            ),
            sample_axis("opsz", "Optical Size", 20.0, 24.0, 48.0, Vec::new()),
        ];

        let mut space = FontSpace {
            axes: base_axes.clone(),
            mappings: vec![SpaceMapping {
                name: "Sparse".into(),
                input: loc(&[(opsz, 48.0)]),
                output: loc(&[(opsz, 36.0)]),
            }],
            ..FontSpace::default()
        };
        normalize_mappings_for_space(&mut space).unwrap();
        assert_eq!(space.mappings.len(), 1);
        assert_eq!(space.mappings[0].input, loc(&[(wght, 80.0), (opsz, 48.0)]));
        assert_eq!(space.mappings[0].output, loc(&[(wght, 80.0), (opsz, 36.0)]));

        let invalid_cases = [
            (
                "unknown_in_nonzero",
                loc(&[(grad, 50.0), (opsz, 48.0)]),
                loc(&[(opsz, 36.0)]),
            ),
            (
                "unknown_in_zero",
                loc(&[(grad, 0.0), (opsz, 48.0)]),
                loc(&[(opsz, 36.0)]),
            ),
            ("unknown_out", loc(&[(opsz, 48.0)]), loc(&[(grad, 10.0)])),
            ("empty_in", loc(&[]), loc(&[(opsz, 36.0)])),
            ("empty_out", loc(&[(opsz, 48.0)]), loc(&[])),
        ];
        for (name, input, output) in invalid_cases {
            let mut bad = FontSpace {
                axes: base_axes.clone(),
                mappings: vec![SpaceMapping {
                    name: name.into(),
                    input,
                    output,
                }],
                ..FontSpace::default()
            };
            assert!(
                normalize_mappings_for_space(&mut bad).is_err(),
                "expected error for mapping case '{name}'"
            );
        }
    }

    #[test]
    fn test_resolve_source_axes_rejects_unknown_invalid_and_duplicate_tags() {
        let font = Font::load_from_string(
            r#"{
.formatVersion = 3;
axes = ({ name = Weight; tag = wght; });
familyName = "Test";
fontMaster = ({ axesValues = (400); id = "M1"; name = Regular; });
glyphs = ();
unitsPerEm = 1000;
}"#,
        )
        .unwrap();

        let unknown = vec![
            sample_axis("wght", "Weight", 400.0, 400.0, 400.0, vec![]),
            sample_axis("FILL", "Fill", 0.0, 0.0, 1.0, vec![]),
        ];
        assert!(resolve_source_axes(unknown, &font).is_err());

        let invalid = vec![sample_axis("TOOLONG", "Bad", 0.0, 0.0, 1.0, vec![])];
        assert!(resolve_source_axes(invalid, &font).is_err());

        let duplicate = vec![
            sample_axis("wght", "Weight", 400.0, 400.0, 400.0, vec![]),
            sample_axis("wght", "Weight 2", 400.0, 400.0, 400.0, vec![]),
        ];
        assert!(resolve_source_axes(duplicate, &font).is_err());
    }

    #[test]
    fn test_parse_conditions_and_validate_rule_axes() {
        let inverted = IndexMap::from([("FILL".to_owned(), [Some(100.0), Some(50.0)])]);
        assert!(parse_conditions(&inverted).is_err());

        let equal = IndexMap::from([("FILL".to_owned(), [Some(50.0), Some(50.0)])]);
        assert!(parse_conditions(&equal).is_ok());

        let axes = vec![sample_axis("FILL", "Fill", 0.0, 0.0, 1.0, vec![])];
        let valid_rule = SpaceRule {
            conditions: vec![(Tag::new(b"FILL"), Some(0.5), None)],
            substitutions: vec![],
        };
        assert!(validate_rule_axes(&[valid_rule], &axes).is_ok());

        let bad_rule = SpaceRule {
            conditions: vec![(Tag::new(b"GRAD"), Some(0.5), None)],
            substitutions: vec![],
        };
        assert!(validate_rule_axes(&[bad_rule], &axes).is_err());

        // Duplicate space-padded tags are rejected in conditions and mappings.
        let dup_cond = IndexMap::from([
            ("ab".to_owned(), [Some(0.0), None]),
            ("ab  ".to_owned(), [None, Some(1.0)]),
        ]);
        assert!(parse_conditions(&dup_cond).is_err());
        let dup_map = IndexMap::from([("ab".to_owned(), 0.0), ("ab  ".to_owned(), 1.0)]);
        assert!(parse_tag_coords(&dup_map).is_err());

        // Point-axis surviving rules are rejected.
        let point_axes = vec![sample_axis("FILL", "Fill", 0.0, 0.0, 0.0, vec![])];
        let point_rule = SpaceRule {
            conditions: vec![(Tag::new(b"FILL"), Some(0.0), None)],
            substitutions: vec![],
        };
        assert!(validate_surviving_rule_axes(&[point_rule], &point_axes).is_err());
    }

    #[test]
    fn test_validate_axis_config_range_and_map_constraints() {
        // Inverted range and out-of-range default.
        assert!(
            validate_axis_config(&sample_axis("wght", "W", 700.0, 400.0, 100.0, vec![])).is_err()
        );
        assert!(
            validate_axis_config(&sample_axis("wght", "W", 100.0, 50.0, 700.0, vec![])).is_err()
        );
        assert!(
            validate_axis_config(&sample_axis("wght", "W", 100.0, 800.0, 700.0, vec![])).is_err()
        );
        assert!(validate_axis_config(&sample_axis("wght", "W", 0.0, 1.0, 0.0, vec![])).is_err());

        // Map user value outside [min, max].
        let out_of_bounds = sample_axis(
            "wght",
            "W",
            100.0,
            400.0,
            700.0,
            vec![[50.0, 10.0], [100.0, 28.0], [400.0, 80.0], [700.0, 126.0]],
        );
        assert!(validate_axis_config(&out_of_bounds).is_err());

        // Non-monotonic design coordinates.
        let non_mono = sample_axis(
            "wght",
            "W",
            100.0,
            400.0,
            700.0,
            vec![[100.0, 28.0], [400.0, 120.0], [700.0, 80.0]],
        );
        assert!(validate_axis_config(&non_mono).is_err());

        // Conflicting duplicate user coordinate.
        let conflict = sample_axis(
            "wght",
            "W",
            100.0,
            400.0,
            700.0,
            vec![[100.0, 28.0], [400.0, 80.0], [400.0, 81.0], [700.0, 126.0]],
        );
        assert!(validate_axis_config(&conflict).is_err());

        // Reversed monotonic map is valid.
        let reversed = sample_axis(
            "slnt",
            "S",
            -12.0,
            0.0,
            0.0,
            vec![[-12.0, 12.0], [0.0, 0.0]],
        );
        assert!(validate_axis_config(&reversed).is_ok());
    }
}
