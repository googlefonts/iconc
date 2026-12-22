//! Static metadata, naming, glyph order, `STAT`, named instances, and global metrics IR builders.

use super::{InMemoryGlyphSpec, ResolvedSource};
use crate::postprocess::is_family_derived_name_id;
use crate::space::{AxisConfig, FontSpace, axis_design_range, to_ir_variations};
use fontdrasil::coords::{DesignLocation, NormalizedLocation, UserCoord, UserLocation};
use fontdrasil::types::{Axes, Axis, GlyphName};
use fontir::error::Error;
use fontir::ir::{
    AxisValueLabel, DEFAULT_VENDOR_ID, GlobalMetric, GlobalMetrics, GlobalMetricsBuilder,
    GlyphOrder, NameBuilder, NameKey, NamedInstance, StatAxis, StaticMetadata,
};
use glyphs_reader::Font;
use glyphs2fontir::source::{
    add_name_table_entries, names, populate_master_global_metrics, populate_misc_metadata,
    selection_flags, try_name_id,
};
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

/// Builds `StaticMetadata` alongside a boolean indicating whether the default non-hinting `gasp`
/// entry (`0xFFFF -> 0x000F`) was injected because the source defined no effective `gasp` table.
pub(super) fn build_static_metadata(
    source: &Font,
    family_name_override: Option<&str>,
    space: &FontSpace,
    axes: Axes,
    resolved: &[ResolvedSource<'_>],
    default_src: &ResolvedSource<'_>,
) -> Result<(StaticMetadata, bool), Error> {
    let italic_angle = default_src.master.italic_angle().map_or(0.0, |v| -v);
    let flags = selection_flags(source, default_src.master, None);
    let font_names = build_names(source, family_name_override, default_src, flags);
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
    let misc_source = metadata_shell_for_misc(source);
    populate_misc_metadata(
        &mut static_metadata.misc,
        &misc_source,
        default_src.master,
        None,
        flags,
    )?;
    // Icon fonts emit custom ligature FEA directly and already decompose components in preflight.
    static_metadata.misc.feature_generation = Some(Vec::new());
    static_metadata.misc.decompose_components = None;
    static_metadata.misc.gasp =
        parse_explicit_gasp_ranges(source.custom_parameters.gasp_table.as_ref());
    let uses_default_gasp = static_metadata.misc.gasp.is_empty();
    if uses_default_gasp {
        static_metadata.misc.gasp.push(GaspRange {
            range_max_ppem: NONHINTING_GASP_MAX_PPEM,
            range_gasp_behavior: NONHINTING_GASP_BEHAVIOR,
        });
    }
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
        static_metadata.set_stat(stat_axes, elided_fallback);
    }
    Ok((static_metadata, uses_default_gasp))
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
                    let coord = match inst.location.get(axis.tag) {
                        Some(v) => {
                            let (axis_lo, axis_hi) = axis_design_range(axis);
                            let design = v.to_f64();
                            if !(axis_lo..=axis_hi).contains(&design) {
                                return None;
                            }
                            v.to_user(&axis.converter)
                        }
                        None => axis.default,
                    };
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
///
/// Returns [`Error::NoDefaultMaster`] if no authored master sits at the default location across
/// `axes`, preventing empty-map or missing-default-region panics downstream.
pub(super) fn build_global_metrics(
    source: &Font,
    resolved: &[ResolvedSource<'_>],
    num_authored: usize,
    axes: &Axes,
) -> Result<GlobalMetrics, Error> {
    let mut builder = GlobalMetricsBuilder::new();
    let mut has_default = false;
    for src in resolved.iter().filter(|src| src.pool_idx < num_authored) {
        if axes
            .iter()
            .all(|axis| src.nloc.get(axis.tag).is_none_or(|v| v.to_f64() == 0.0))
        {
            has_default = true;
        }
        populate_master_global_metrics(&mut builder, &src.nloc, source, src.master, None);
        // `build_vertical` is `false`, so pin vertical metrics constant to avoid orphan `MVAR`
        // deltas when master `vhea*` parameters differ.
        for metric in [
            GlobalMetric::VheaAscender,
            GlobalMetric::VheaDescender,
            GlobalMetric::VheaLineGap,
            GlobalMetric::VheaCaretSlopeRise,
            GlobalMetric::VheaCaretSlopeRun,
            GlobalMetric::VheaCaretOffset,
        ] {
            builder.set(metric, src.nloc.clone(), 0.0);
        }
    }
    if !has_default {
        return Err(Error::NoDefaultMaster);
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

fn build_names(
    source: &Font,
    family_name_override: Option<&str>,
    default_src: &ResolvedSource<'_>,
    flags: SelectionFlags,
) -> HashMap<NameKey, String> {
    // Delegate directly to `glyphs2fontir::source::names` whenever the target uses the source's
    // own family name, default master (its `ExportStyle` always reads `source.default_master()`),
    // and non-blank `vendorID` (`names()` does not normalize blank vendor strings to 4 spaces).
    if family_name_override.is_none()
        && std::ptr::eq(default_src.master, source.default_master())
        && source.vendor_id().is_none_or(|v| !v.trim().is_empty())
    {
        return names(source, None, flags);
    }

    let mut builder = NameBuilder::default();
    builder.set_version(source.version_major, source.version_minor);

    for (key, value) in source.default_names() {
        if let Some(name_id) = try_name_id(key)
            && !(family_name_override.is_some() && is_family_derived_name_id(name_id))
        {
            builder.add(name_id, value.to_owned());
        }
    }

    let family = family_name_override.map_or_else(
        || source.get_default_name("familyNames").unwrap_or_default(),
        str::trim,
    );
    let subfamily = if flags.contains(SelectionFlags::BOLD | SelectionFlags::ITALIC) {
        "Bold Italic"
    } else if flags.contains(SelectionFlags::BOLD) {
        "Bold"
    } else if flags.contains(SelectionFlags::ITALIC) {
        "Italic"
    } else {
        "Regular"
    };
    builder.add(NameId::FAMILY_NAME, family.to_owned());
    builder.add(NameId::SUBFAMILY_NAME, subfamily.to_owned());
    if !builder.contains_key(NameId::TYPOGRAPHIC_FAMILY_NAME) {
        builder.add(NameId::TYPOGRAPHIC_FAMILY_NAME, family.to_owned());
    }
    if !builder.contains_key(NameId::TYPOGRAPHIC_SUBFAMILY_NAME) {
        builder.add(
            NameId::TYPOGRAPHIC_SUBFAMILY_NAME,
            default_src.style_name.to_owned(),
        );
    }

    if family_name_override.is_none() {
        add_name_table_entries(&mut builder, source, None);
    } else {
        for entry in &source.custom_parameters.name_table_entries {
            let name_id = NameId::new(entry.name_id);
            if !is_family_derived_name_id(name_id) {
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
        }
    }

    let vendor_id = source
        .vendor_id()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(DEFAULT_VENDOR_ID);
    builder.build(vendor_id)
}

/// Builds a shallow metadata-only [`Font`] shell for [`populate_misc_metadata`].
///
/// Leaving `glyphs`, `glyph_order`, `masters`, and `user_data` empty avoids cloning thousands of
/// glyphs, avoids scanning them for unused UVS entries, ignores unused `ufo2ft.featureWriters`
/// userData, strips out-of-range `openTypeHeadFlags` bits (preventing shift overflow in
/// `glyphs2fontir`), and suppresses duplicate `gasp_table` warnings (parsed strictly below).
fn metadata_shell_for_misc(source: &Font) -> Font {
    let mut custom_parameters = source.custom_parameters.clone();
    if let Some(bits) = &mut custom_parameters.head_flags {
        bits.retain(|&b| (0..16).contains(&b));
    }
    custom_parameters.gasp_table = None;
    Font {
        custom_parameters,
        version_major: source.version_major,
        version_minor: source.version_minor,
        date: source.date.clone(),
        all_names: source.all_names.clone(),
        instances: source.instances.clone(),
        ..Font::default()
    }
}

/// Parses explicit `gasp Table` entries strictly (preserving valid `0x0000` and rejecting
/// out-of-range PPEM values or negative/reserved behavior bits instead of truncating).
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
