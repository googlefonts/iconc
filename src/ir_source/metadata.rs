//! Static metadata, naming, glyph order, `STAT`, named instances, and global metrics IR builders.

use super::{InMemoryGlyphSpec, ResolvedSource};
use crate::postprocess::is_family_derived_name_id;
use crate::space::{AxisConfig, FontSpace, axis_design_range, to_ir_variations};
use fontdrasil::coords::{DesignLocation, NormalizedLocation, UserCoord, UserLocation};
use fontdrasil::types::{Axes, Axis, GlyphName};
use fontir::error::Error;
use fontir::ir::{
    AxisValueLabel, DEFAULT_VENDOR_ID, GlobalMetric, GlobalMetrics, GlobalMetricsBuilder,
    GlyphOrder, MetaTableValues, MiscMetadata, NameBuilder, NameKey, NamedInstance, Panose,
    StatAxis, StaticMetadata,
};
use glyphs_reader::{Font, FontMaster};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;
use write_fonts::read::tables::gasp::GaspRangeBehavior;
use write_fonts::tables::gasp::GaspRange;
use write_fonts::tables::head;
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
    let italic_angle = default_src.master.italic_angle().unwrap_or(0.0);
    let selection_flags = compute_selection_flags(source, italic_angle);
    let vendor_id = source
        .vendor_id()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(DEFAULT_VENDOR_ID);
    let font_names = build_names(
        source,
        family_name_override,
        default_src.style_name,
        selection_flags,
        vendor_id,
    );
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
    // `DEFAULT_VENDOR_ID` is 4 spaces (which `Tag::from_str` rejects), so keep `StaticMetadata`'s
    // default tag whenever `vendor_id` is blank.
    let vendor_tag = if vendor_id.trim().is_empty() {
        static_metadata.misc.vendor_id
    } else {
        Tag::from_str(vendor_id).map_err(|cause| Error::InvalidTag {
            raw_tag: vendor_id.to_owned(),
            cause,
        })?
    };
    static_metadata.misc = build_misc_metadata(
        static_metadata.misc,
        source,
        default_src.master,
        vendor_tag,
        selection_flags,
    );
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
/// intermediate masters so `template_master` metrics do not skew `MVAR`. At the default location
/// across `axes`, only `resolved[default_idx]` is recorded (skipping any other authored master
/// that also sits at exact `0.0` across all variable axes so duplicate snapped near-default
/// masters cannot overwrite or mix the chosen default master's metrics). `fontbe` automatically
/// omits `MVAR` when all masters share identical metrics and emits `MVAR` when metrics vary.
///
/// Returns [`Error::NoDefaultMaster`] if `resolved[default_idx]` is not an authored master
/// sitting at the default location across `axes`, preventing empty-map or missing-default-region
/// panics downstream.
pub(super) fn build_global_metrics(
    resolved: &[ResolvedSource<'_>],
    num_authored: usize,
    default_idx: usize,
    axes: &Axes,
    upem: u16,
) -> Result<GlobalMetrics, Error> {
    let mut builder = GlobalMetricsBuilder::new();
    let mut has_default = false;
    for (idx, src) in resolved
        .iter()
        .enumerate()
        .filter(|(_, src)| src.pool_idx < num_authored)
    {
        if axes
            .iter()
            .all(|axis| src.nloc.get(axis.tag).is_none_or(|v| v.to_f64() == 0.0))
        {
            if idx != default_idx {
                continue;
            }
            has_default = true;
        }
        record_master_metrics(&mut builder, &src.nloc, src.master, upem);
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

fn compute_selection_flags(source: &Font, italic_angle: f64) -> SelectionFlags {
    let style = if italic_angle != 0.0 {
        SelectionFlags::ITALIC
    } else {
        SelectionFlags::REGULAR
    };
    let typo = if source.custom_parameters.use_typo_metrics == Some(true) {
        SelectionFlags::USE_TYPO_METRICS
    } else {
        SelectionFlags::empty()
    };
    style | typo
}

fn try_name_id(key: &str) -> Option<NameId> {
    match key {
        "copyrights" => Some(NameId::COPYRIGHT_NOTICE),
        "familyNames" => Some(NameId::FAMILY_NAME),
        "uniqueID" => Some(NameId::UNIQUE_ID),
        "versionString" => Some(NameId::VERSION_STRING),
        "postscriptFontName" => Some(NameId::POSTSCRIPT_NAME),
        "trademarks" => Some(NameId::TRADEMARK),
        "manufacturers" => Some(NameId::MANUFACTURER),
        "designers" => Some(NameId::DESIGNER),
        "descriptions" => Some(NameId::DESCRIPTION),
        "manufacturerURL" => Some(NameId::VENDOR_URL),
        "designerURL" => Some(NameId::DESIGNER_URL),
        "licenses" => Some(NameId::LICENSE_DESCRIPTION),
        "licenseURL" => Some(NameId::LICENSE_URL),
        "sampleTexts" => Some(NameId::SAMPLE_TEXT),
        "WWSFamilyName" => Some(NameId::WWS_FAMILY_NAME),
        "WWSSubfamilyName" => Some(NameId::WWS_SUBFAMILY_NAME),
        "preferredFamilyNames" => Some(NameId::TYPOGRAPHIC_FAMILY_NAME),
        "preferredSubfamilyNames" => Some(NameId::TYPOGRAPHIC_SUBFAMILY_NAME),
        "variationsPostScriptNamePrefix" => Some(NameId::VARIATIONS_POSTSCRIPT_NAME_PREFIX),
        _ => None,
    }
}

fn build_names(
    source: &Font,
    family_name_override: Option<&str>,
    default_style_name: &str,
    selection_flags: SelectionFlags,
    vendor_id: &str,
) -> HashMap<NameKey, String> {
    let mut builder = NameBuilder::default();
    builder.set_version(source.version_major, source.version_minor);

    for (key, value) in source.default_names() {
        if let Some(name_id) = try_name_id(key) {
            if family_name_override.is_some() && is_family_derived_name_id(name_id) {
                continue;
            }
            builder.add(name_id, value.to_owned());
        }
    }

    let family = family_name_override
        .map(str::trim)
        .unwrap_or_else(|| source.get_default_name("familyNames").unwrap_or_default());
    let subfamily = if selection_flags.contains(SelectionFlags::ITALIC) {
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
            default_style_name.to_owned(),
        );
    }

    for entry in &source.custom_parameters.name_table_entries {
        let name_id = NameId::new(entry.name_id);
        if family_name_override.is_some() && is_family_derived_name_id(name_id) {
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

    builder.build(vendor_id)
}

fn build_misc_metadata(
    base: MiscMetadata,
    source: &Font,
    default_master: &FontMaster,
    vendor_id: Tag,
    selection_flags: SelectionFlags,
) -> MiscMetadata {
    let params = &source.custom_parameters;
    let lowest_rec_ppm = params
        .lowest_rec_ppem
        .and_then(|ppem| u16::try_from(ppem).ok())
        .unwrap_or(base.lowest_rec_ppm);
    let head_flags = params
        .head_flags
        .as_deref()
        .map_or(base.head_flags, parse_head_flags);

    MiscMetadata {
        selection_flags,
        vendor_id,
        fs_type: params.fs_type,
        is_fixed_pitch: params.is_fixed_pitch,
        unicode_range_bits: params
            .unicode_range_bits
            .as_ref()
            .map(|bits| bits.iter().copied().collect()),
        codepage_range_bits: params
            .codepage_range_bits
            .as_ref()
            .map(|bits| bits.iter().copied().collect()),
        lowest_rec_ppm,
        head_flags,
        panose: resolve_panose(default_master, source),
        version_major: source.version_major,
        version_minor: source.version_minor,
        feature_generation: Some(Vec::new()),
        meta_table: resolve_meta_table(source, default_master),
        gasp: build_gasp_ranges(params.gasp_table.as_ref()),
        ..base
    }
}

fn parse_head_flags(bit_indices: &[i64]) -> head::Flags {
    let mask = bit_indices.iter().fold(0u16, |acc, &bit| {
        u32::try_from(bit)
            .ok()
            .and_then(|shift| 1u16.checked_shl(shift))
            .map_or(acc, |flag| acc | flag)
    });
    head::Flags::from_bits_truncate(mask)
}

fn resolve_panose(default_master: &FontMaster, source: &Font) -> Option<Panose> {
    let raw = default_master
        .custom_parameters
        .panose
        .as_deref()
        .or(source.custom_parameters.panose.as_deref())?;
    let bytes =
        std::array::from_fn(|i| raw.get(i).and_then(|&v| u8::try_from(v).ok()).unwrap_or(0));
    Some(Panose::from(bytes))
}

fn resolve_meta_table(source: &Font, default_master: &FontMaster) -> Option<MetaTableValues> {
    let meta = default_master
        .custom_parameters
        .meta_table
        .as_ref()
        .or(source.custom_parameters.meta_table.as_ref())?;
    Some(MetaTableValues {
        dlng: meta.dlng.clone(),
        slng: meta.slng.clone(),
    })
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

fn record_master_metrics(
    metrics: &mut GlobalMetricsBuilder,
    pos: &NormalizedLocation,
    master: &FontMaster,
    upem: u16,
) {
    let ascender = master.ascender().unwrap_or(0.0);
    let cap_height = master.cap_height().unwrap_or(0.0);
    let descender = master.descender().unwrap_or(0.0);
    let italic_angle = master.italic_angle().unwrap_or(0.0);
    let x_height = master.x_height().unwrap_or(0.0);

    metrics.set(GlobalMetric::CapHeight, pos.clone(), cap_height);
    metrics.set(GlobalMetric::XHeight, pos.clone(), x_height);

    let p = &master.custom_parameters;
    for (metric, value) in [
        (
            GlobalMetric::Os2TypoAscender,
            p.typo_ascender.map(|v| v as f64),
        ),
        (
            GlobalMetric::Os2TypoDescender,
            p.typo_descender.map(|v| v as f64),
        ),
        (
            GlobalMetric::Os2TypoLineGap,
            p.typo_line_gap.map(|v| v as f64),
        ),
        (GlobalMetric::Os2WinAscent, p.win_ascent.map(|v| v as f64)),
        (GlobalMetric::Os2WinDescent, p.win_descent.map(|v| v as f64)),
        (
            GlobalMetric::UnderlineThickness,
            p.underline_thickness.map(|v| v.into_inner()),
        ),
        (
            GlobalMetric::UnderlinePosition,
            p.underline_position.map(|v| v.into_inner()),
        ),
        (
            GlobalMetric::StrikeoutPosition,
            p.strikeout_position.map(|v| v as f64),
        ),
        (
            GlobalMetric::StrikeoutSize,
            p.strikeout_size.map(|v| v as f64),
        ),
        (
            GlobalMetric::SubscriptXOffset,
            p.subscript_x_offset.map(|v| v as f64),
        ),
        (
            GlobalMetric::SubscriptXSize,
            p.subscript_x_size.map(|v| v as f64),
        ),
        (
            GlobalMetric::SubscriptYOffset,
            p.subscript_y_offset.map(|v| v as f64),
        ),
        (
            GlobalMetric::SubscriptYSize,
            p.subscript_y_size.map(|v| v as f64),
        ),
        (
            GlobalMetric::SuperscriptXOffset,
            p.superscript_x_offset.map(|v| v as f64),
        ),
        (
            GlobalMetric::SuperscriptXSize,
            p.superscript_x_size.map(|v| v as f64),
        ),
        (
            GlobalMetric::SuperscriptYOffset,
            p.superscript_y_offset.map(|v| v as f64),
        ),
        (
            GlobalMetric::SuperscriptYSize,
            p.superscript_y_size.map(|v| v as f64),
        ),
        (
            GlobalMetric::HheaAscender,
            p.hhea_ascender.map(|v| v as f64),
        ),
        (
            GlobalMetric::HheaDescender,
            p.hhea_descender.map(|v| v as f64),
        ),
        (GlobalMetric::HheaLineGap, p.hhea_line_gap.map(|v| v as f64)),
    ] {
        if let Some(val) = value {
            metrics.set(metric, pos.clone(), val);
        }
    }
    metrics.set_if_absent(
        GlobalMetric::UnderlinePosition,
        pos,
        -0.075 * f64::from(upem),
    );
    metrics.populate_defaults(
        pos,
        upem,
        Some(x_height),
        Some(ascender),
        Some(descender),
        Some(italic_angle),
    );
}
