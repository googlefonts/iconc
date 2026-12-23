//! Static metadata, naming, glyph order, `STAT`, named instances, and global metrics IR builders.

use super::{InMemoryGlyphSpec, ResolvedSource};
use crate::space::{AxisConfig, FontSpace, to_ir_variations};
use fontdrasil::coords::{DesignLocation, NormalizedLocation, UserCoord, UserLocation};
use fontdrasil::types::{Axes, Axis, GlyphName};
use fontir::error::Error;
use fontir::ir::{
    AxisValueLabel, DEFAULT_VENDOR_ID, GlobalMetrics, GlobalMetricsBuilder, GlyphOrder,
    NameBuilder, NameKey, NamedInstance, StatAxis, StaticMetadata,
};
use glyphs_reader::Font;
use glyphs2fontir::source as g2f;
use std::collections::{BTreeMap, HashMap, HashSet};
use write_fonts::read::tables::gasp::GaspRangeBehavior;
use write_fonts::tables::gasp::GaspRange;
use write_fonts::tables::os2::SelectionFlags;
use write_fonts::types::{NameId, Tag};

const NONHINTING_GASP_MAX_PPEM: u16 = 0xFFFF;
const NONHINTING_GASP_BEHAVIOR: GaspRangeBehavior = GaspRangeBehavior::from_bits_truncate(0x000F);

pub(super) fn default_design_location(axes: &Axes) -> DesignLocation {
    axes.iter()
        .map(|a| (a.tag, a.default.to_design(&a.converter)))
        .collect()
}

pub(super) fn build_static_metadata(
    source: &Font,
    family_name_override: Option<&str>,
    space: &FontSpace,
    axes: Axes,
    resolved: &[ResolvedSource<'_>],
    default_src: &ResolvedSource<'_>,
) -> Result<StaticMetadata, Error> {
    let italic_angle = default_src.master.italic_angle().map(|v| -v).unwrap_or(0.0);
    let selection_flags = g2f::selection_flags(source, default_src.master, None);
    let font_names = build_names(source, default_src, family_name_override, selection_flags);
    let variations = to_ir_variations(&space.rules, &axes)?;
    let named_instances = build_named_instances(space, &axes);
    let global_locations: HashSet<NormalizedLocation> =
        resolved.iter().map(|r| r.nloc.clone()).collect();

    let mut static_metadata = StaticMetadata::new(
        source.units_per_em,
        font_names,
        axes.into_inner(),
        named_instances,
        global_locations,
        None,
        italic_angle,
        None,
        false,
    )?;
    g2f::populate_misc_metadata(
        &mut static_metadata.misc,
        source,
        default_src.master,
        None,
        selection_flags,
    )?;
    // `iconc` synthesizes its own ligature FEA and intentionally disables fontc's automatic
    // feature writers (kern/mark/mkmk/curs).
    static_metadata.misc.feature_generation = Some(Vec::new());
    // Keep `misc.gasp` consistent with `has_effective_gasp` (preserving valid OpenType `0x0000`
    // behavior, rejecting out-of-range values, and falling back to non-hinting `0xFFFF -> 0x000F`).
    static_metadata.misc.gasp = build_gasp_ranges(source.custom_parameters.gasp_table.as_ref());
    static_metadata.variations = variations;
    let stat_axes = build_stat_axes(space, &static_metadata.axes);
    let elided_fallback = space
        .elided_fallback_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if !stat_axes.is_empty()
        && (stat_axes.iter().any(|a| !a.labels.is_empty()) || elided_fallback.is_some())
    {
        static_metadata.set_stat(stat_axes, elided_fallback)?;
    }
    Ok(static_metadata)
}

pub(super) fn build_glyph_order(
    source_order: &[impl AsRef<str>],
    glyph_specs: &[InMemoryGlyphSpec],
) -> GlyphOrder {
    let mut pending: HashMap<&str, &GlyphName> = glyph_specs
        .iter()
        .map(|s| (s.glyph_name.as_str(), &s.glyph_name))
        .collect();
    let mut ordered = Vec::with_capacity(pending.len());
    for raw in source_order {
        if let Some(name) = pending.remove(raw.as_ref()) {
            ordered.push(name.clone());
        }
    }
    let leftover_start = ordered.len();
    ordered.extend(pending.into_values().cloned());
    ordered[leftover_start..].sort();
    ordered.into_iter().collect()
}

pub(super) fn build_named_instances(space: &FontSpace, axes: &Axes) -> Vec<NamedInstance> {
    space
        .instances
        .iter()
        .filter_map(|inst| {
            let location = axes
                .iter()
                .map(|axis| {
                    let coord = inst
                        .location
                        .get(axis.tag)
                        .map(|v| v.to_user(&axis.converter))
                        .unwrap_or(axis.default);
                    (axis.min <= coord && coord <= axis.max).then_some((axis.tag, coord))
                })
                .collect::<Option<UserLocation>>()?;
            Some(NamedInstance {
                name: inst.name.clone(),
                postscript_name: None,
                location,
            })
        })
        .collect()
}

/// Builds native `fontir` `STAT` axes directly from `space.axes` labels, auto-sliced to the
/// target's surviving `fvar` axes and ranges.
pub(super) fn build_stat_axes(space: &FontSpace, axes: &Axes) -> Vec<StatAxis> {
    let mut stat_axes = Vec::with_capacity(axes.len());
    for cfg_axis in &space.axes {
        if let Ok(tag) = Tag::new_checked(cfg_axis.tag.as_bytes())
            && let Some(axis) = axes.get(&tag)
            && stat_axes.iter().all(|s: &StatAxis| s.tag != tag)
        {
            stat_axes.push(StatAxis {
                tag,
                name: axis.ui_label_name().to_owned(),
                labels: build_stat_labels(cfg_axis, axis),
            });
        }
    }
    stat_axes
}

/// Records global metrics for authored masters (`pool_idx < num_authored`), skipping synthesized
/// intermediate masters so `template_master` metrics do not skew `MVAR`. `fontbe` automatically
/// omits `MVAR` when all masters share identical metrics and emits `MVAR` when metrics vary.
pub(super) fn build_global_metrics(
    source: &Font,
    resolved: &[ResolvedSource<'_>],
    num_authored: usize,
    axes: &Axes,
) -> Result<GlobalMetrics, Error> {
    let mut builder = GlobalMetricsBuilder::new();
    for src in resolved.iter().filter(|src| src.pool_idx < num_authored) {
        g2f::populate_master_global_metrics(&mut builder, &src.nloc, source, src.master, None);
    }
    builder.build(axes)
}

fn build_stat_labels(cfg_axis: &AxisConfig, axis: &Axis) -> Vec<AxisValueLabel> {
    let range = axis.min.into_inner()..=axis.max.into_inner();
    cfg_axis
        .stat
        .iter()
        .filter_map(|v| {
            let value = UserCoord::new(v.value).into_inner();
            range.contains(&value).then(|| AxisValueLabel {
                name: v.name.clone(),
                value,
                min_value: None,
                max_value: None,
                linked_value: v
                    .linked
                    .map(|x| UserCoord::new(x).into_inner())
                    .filter(|x| range.contains(x)),
                elidable: v.elidable,
                older_sibling: false,
            })
        })
        .collect()
}

fn is_family_derived_name_id(id: NameId) -> bool {
    matches!(
        id,
        NameId::FAMILY_NAME
            | NameId::UNIQUE_ID
            | NameId::FULL_NAME
            | NameId::POSTSCRIPT_NAME
            | NameId::TYPOGRAPHIC_FAMILY_NAME
            | NameId::WWS_FAMILY_NAME
            | NameId::VARIATIONS_POSTSCRIPT_NAME_PREFIX
    )
}

fn build_names(
    source: &Font,
    default_src: &ResolvedSource<'_>,
    family_name_override: Option<&str>,
    selection_flags: SelectionFlags,
) -> HashMap<NameKey, String> {
    // Delegate directly to `glyphs2fontir::source::names` whenever there is no family override and
    // the target's default master matches the source font's default master.
    if family_name_override.is_none()
        && source
            .default_master()
            .is_some_and(|m| std::ptr::eq(m, default_src.master))
    {
        return g2f::names(source, None, selection_flags);
    }

    let mut builder = NameBuilder::default();
    builder.set_version(source.version_major, source.version_minor);

    for (key, value) in source.default_names() {
        if let Some(name_id) = g2f::try_name_id(key) {
            if family_name_override.is_some() && is_family_derived_name_id(name_id) {
                continue;
            }
            builder.add(name_id, value.to_owned());
        }
    }

    let family = family_name_override
        .map(str::trim)
        .unwrap_or_else(|| source.get_default_name("familyNames").unwrap_or_default());
    let subfamily = if selection_flags.contains(SelectionFlags::BOLD | SelectionFlags::ITALIC) {
        "Bold Italic"
    } else if selection_flags.contains(SelectionFlags::BOLD) {
        "Bold"
    } else if selection_flags.contains(SelectionFlags::ITALIC) {
        "Italic"
    } else {
        "Regular"
    };
    builder.add(NameId::FAMILY_NAME, family.to_owned());
    builder.add(NameId::SUBFAMILY_NAME, subfamily.to_owned());
    if family_name_override.is_some() || !builder.contains_key(NameId::TYPOGRAPHIC_FAMILY_NAME) {
        builder.add(NameId::TYPOGRAPHIC_FAMILY_NAME, family.to_owned());
    }
    if !builder.contains_key(NameId::TYPOGRAPHIC_SUBFAMILY_NAME) {
        builder.add(
            NameId::TYPOGRAPHIC_SUBFAMILY_NAME,
            default_src.style_name.to_owned(),
        );
    }

    if family_name_override.is_some() {
        for entry in &source.custom_parameters.name_table_entries {
            let name_id = NameId::new(entry.name_id);
            if is_family_derived_name_id(name_id) {
                continue;
            }
            builder.add_record(
                NameKey {
                    name_id,
                    platform_id: entry.platform_id,
                    encoding_id: entry.encoding_id,
                    lang_id: entry.lang_id,
                },
                entry.value.clone(),
            );
        }
    } else {
        g2f::add_name_table_entries(&mut builder, source, None);
    }

    let vendor_id = source
        .vendor_id()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(DEFAULT_VENDOR_ID);
    builder.build(vendor_id)
}

/// Returns `true` if `source` defines at least one valid explicit `gasp` range (i.e. does not fall
/// back to the default non-hinting `0xFFFF -> 0x000F` entry).
pub(crate) fn has_effective_gasp(source: &Font) -> bool {
    !parse_explicit_gasp_ranges(source.custom_parameters.gasp_table.as_ref()).is_empty()
}

fn parse_explicit_gasp_ranges(gasp_table: Option<&BTreeMap<i64, i64>>) -> Vec<GaspRange> {
    gasp_table
        .into_iter()
        .flatten()
        .filter_map(|(&max_ppem, &behavior)| {
            let range_max_ppem = u16::try_from(max_ppem).ok()?;
            let behavior_bits = u16::try_from(behavior).ok()?;
            let range_gasp_behavior = GaspRangeBehavior::from_bits(behavior_bits)?;
            Some(GaspRange {
                range_max_ppem,
                range_gasp_behavior,
            })
        })
        .collect()
}

fn build_gasp_ranges(gasp_table: Option<&BTreeMap<i64, i64>>) -> Vec<GaspRange> {
    let ranges = parse_explicit_gasp_ranges(gasp_table);
    if ranges.is_empty() {
        vec![GaspRange {
            range_max_ppem: NONHINTING_GASP_MAX_PPEM,
            range_gasp_behavior: NONHINTING_GASP_BEHAVIOR,
        }]
    } else {
        ranges
    }
}
