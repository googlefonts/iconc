//! Corner/intermediate master synthesis driven by multi-axis mappings and
//! [`fontdrasil::variations::VariationModel`].

use crate::error::{Error, Result};
use crate::space::{FontSpace, SourceLocation, normalize_mappings_for_space};
use font_types::Tag;
use fontdrasil::coords::{DesignLocation, NormalizedCoord, NormalizedLocation};
use fontdrasil::types::Axes;
use fontdrasil::variations::{RoundingBehaviour, VariationModel};
use fontir::ir;
use kurbo::{BezPath, PathEl, Point};
use std::collections::{HashMap, hash_map::Entry};

/// Per-axis design-space tolerance for matching master and default locations.
pub(crate) const LOCATION_EPSILON: f64 = 1e-9;

/// Reusable per-thread flat scratch buffers eliminating per-glyph `Vec<f64>` heap allocations.
#[derive(Clone, Debug, Default)]
pub(crate) struct SynthScratch {
    masters_flat: Vec<f64>,
    out_vals: Vec<f64>,
}

/// Precompiled [`VariationModel`] master weights for synthesizing intermediate masters directly
/// on `fontir::ir::GlyphInstance` (`kurbo::BezPath`) coordinate vectors.
#[derive(Clone, Debug)]
pub(crate) struct SynthVariationPlan {
    axis_order: Vec<Tag>,
    authored_locs: Vec<NormalizedLocation>,
    default_master_idx: usize,
    synth_locs: Vec<NormalizedLocation>,
    target_weights: Vec<Vec<(usize, f64)>>,
}

/// Builds a [`NormalizedLocation`] set to exact `0.0` across every axis in `axes`.
pub(crate) fn origin_normalized_location(axes: &Axes) -> NormalizedLocation {
    axes.iter()
        .map(|axis| (axis.tag, NormalizedCoord::default()))
        .collect()
}

/// Precomputes normalized axis-fitted master/target coordinates and sparse linear interpolation
/// weights from [`VariationModel`].
pub(crate) fn build_synth_variation_plan(
    axes: &Axes,
    source_locations: &[DesignLocation],
    target_locations: &[DesignLocation],
) -> Result<SynthVariationPlan> {
    let axis_order = axes.axis_order();
    let default_master_idx = source_locations
        .iter()
        .position(|m| is_default_design_location(axes, m, 0.0))
        .or_else(|| {
            source_locations
                .iter()
                .position(|m| is_default_design_location(axes, m, LOCATION_EPSILON))
        });
    let origin_nloc = origin_normalized_location(axes);
    // Snap every near-default master within `LOCATION_EPSILON` to exact origin so duplicates
    // deduplicate cleanly instead of creating spurious near-zero variation regions.
    let authored_locs: Vec<NormalizedLocation> = source_locations
        .iter()
        .map(|m| {
            if is_default_design_location(axes, m, LOCATION_EPSILON) {
                origin_nloc.clone()
            } else {
                to_fitted_normalized_location(axes, m)
            }
        })
        .collect();
    let synth_locs: Vec<NormalizedLocation> = target_locations
        .iter()
        .map(|m| to_fitted_normalized_location(axes, m))
        .collect();
    let source_refs: Vec<&NormalizedLocation> = authored_locs.iter().collect();
    let target_weights =
        compile_weights(&axis_order, &source_refs, &synth_locs, default_master_idx)?;
    let default_master_idx = default_master_idx.unwrap_or(0);

    Ok(SynthVariationPlan {
        axis_order,
        authored_locs,
        default_master_idx,
        synth_locs,
        target_weights,
    })
}

/// Synthesizes target master outlines for one glyph using `plan` and reusable `scratch` buffers.
pub(crate) fn execute_schedule_for_masters(
    plan: &SynthVariationPlan,
    glyph_name: &str,
    masters: &[Option<ir::GlyphInstance>],
    scratch: &mut SynthScratch,
) -> Result<Vec<ir::GlyphInstance>> {
    if masters.len() != plan.authored_locs.len() {
        return Err(Error::Synth(format!(
            "Master count mismatch in glyph '{glyph_name}': expected {}, got {}",
            plan.authored_locs.len(),
            masters.len(),
        )));
    }
    if masters.iter().all(Option::is_some)
        && let Some(template) = masters
            .get(plan.default_master_idx)
            .and_then(Option::as_ref)
    {
        return apply_weights(
            &plan.target_weights,
            glyph_name,
            masters.iter().flatten(),
            template,
            scratch,
        );
    }

    // Sparse fallback when a glyph is defined only in a subset of masters.
    let mut present_locs = Vec::with_capacity(masters.len());
    let mut present_masters = Vec::with_capacity(masters.len());
    let mut present_default = None;
    for (idx, (slot, loc)) in masters.iter().zip(&plan.authored_locs).enumerate() {
        if let Some(m) = slot.as_ref() {
            if idx == plan.default_master_idx {
                present_default = Some(present_locs.len());
            }
            present_locs.push(loc);
            present_masters.push(m);
        }
    }
    let Some(template) = present_default
        .map(|idx| present_masters[idx])
        .or_else(|| present_masters.first().copied())
    else {
        return Err(Error::Synth(format!(
            "No authored masters found for '{glyph_name}'"
        )));
    };

    let sub_weights = compile_weights(
        &plan.axis_order,
        &present_locs,
        &plan.synth_locs,
        present_default,
    )?;
    apply_weights(&sub_weights, glyph_name, present_masters, template, scratch)
}

/// Consumes `space.mappings` to synthesize corner/intermediate masters via [`VariationModel`] and
/// appends synthetic [`SourceLocation`] entries, returning the sample locations to interpolate.
pub(crate) fn prepare_synth_space_in_memory(space: &mut FontSpace) -> Result<Vec<DesignLocation>> {
    normalize_mappings_for_space(space)?;
    let mappings = std::mem::take(&mut space.mappings);
    if mappings.is_empty() {
        return Ok(Vec::new());
    }

    let base_pool_idx = space.sources.len();
    let mut synth_locs: Vec<DesignLocation> = Vec::with_capacity(mappings.len());

    for entry in mappings {
        // Deduplicate by target placement (`entry.input`) against all authored and already-added
        // synthetic masters so `fontir` never sees duplicate master locations.
        if space
            .sources
            .iter()
            .any(|existing| locations_equal(&existing.location, &entry.input))
        {
            continue;
        }

        // Reuse an already-scheduled synthetic master when multiple mappings sample the same
        // source coordinate (`entry.output`).
        let pool_idx = match synth_locs
            .iter()
            .position(|loc| locations_equal(loc, &entry.output))
        {
            Some(existing_idx) => base_pool_idx + existing_idx,
            None => {
                let idx = base_pool_idx + synth_locs.len();
                synth_locs.push(entry.output);
                idx
            }
        };
        space.sources.push(SourceLocation {
            pool_idx,
            style_name: entry.name,
            location: entry.input,
        });
    }

    Ok(synth_locs)
}

/// Evaluates [`VariationModel::new_extrapolating`] once on the M-dimensional identity basis to
/// obtain sparse linear master weights `Vec<(master_idx, weight)>` per synthesized target.
fn compile_weights(
    axis_order: &[Tag],
    source_locs: &[&NormalizedLocation],
    target_locs: &[NormalizedLocation],
    preferred_default: Option<usize>,
) -> Result<Vec<Vec<(usize, f64)>>> {
    if source_locs.is_empty() {
        return Err(Error::Synth("No source master locations provided".into()));
    }

    let mut seen_refs: HashMap<&NormalizedLocation, usize> =
        HashMap::with_capacity(source_locs.len());
    let mut unique_sources: Vec<(usize, &NormalizedLocation)> =
        Vec::with_capacity(source_locs.len());
    for (idx, &loc) in source_locs.iter().enumerate() {
        match seen_refs.entry(loc) {
            Entry::Vacant(slot) => {
                slot.insert(unique_sources.len());
                unique_sources.push((idx, loc));
            }
            Entry::Occupied(slot) => {
                // Keep exact-first selection when an earlier near-default snapped onto the same
                // origin without reordering `unique_sources` when there are no duplicates.
                if preferred_default == Some(idx) {
                    unique_sources[*slot.get()].0 = idx;
                }
            }
        }
    }
    if unique_sources.len() == 1 {
        return Ok(vec![vec![(unique_sources[0].0, 1.0)]; target_locs.len()]);
    }
    if !unique_sources.iter().any(|&(_, loc)| loc.is_default()) {
        return Err(Error::Synth(
            "Cannot synthesize masters without a source master at the default location".into(),
        ));
    }

    let model = VariationModel::new_extrapolating(
        seen_refs.into_keys().cloned().collect(),
        axis_order.to_vec(),
    );
    let m = unique_sources.len();
    let basis: HashMap<NormalizedLocation, Vec<f64>> = unique_sources
        .iter()
        .enumerate()
        .map(|(basis_idx, &(_, loc))| {
            let unit = (0..m)
                .map(|i| if i == basis_idx { 1.0 } else { 0.0 })
                .collect();
            (loc.clone(), unit)
        })
        .collect();
    let basis_deltas = model
        .deltas_with_rounding(&basis, RoundingBehaviour::None)
        .map_err(|e| Error::Synth(format!("VariationModel delta computation failed: {e}")))?;

    target_locs
        .iter()
        .map(|target| {
            let sparse: Vec<(usize, f64)> = model
                .interpolate_from_deltas(target, &basis_deltas)
                .into_iter()
                .enumerate()
                .filter(|&(_, w)| w != 0.0)
                .map(|(basis_idx, w)| (unique_sources[basis_idx].0, w))
                .collect();
            if sparse.is_empty() {
                Err(Error::Synth(format!(
                    "No source master supports synthesized location {target:?}"
                )))
            } else {
                Ok(sparse)
            }
        })
        .collect()
}

fn apply_weights<'a>(
    target_weights: &[Vec<(usize, f64)>],
    glyph_name: &str,
    masters: impl IntoIterator<Item = &'a ir::GlyphInstance>,
    template: &ir::GlyphInstance,
    scratch: &mut SynthScratch,
) -> Result<Vec<ir::GlyphInstance>> {
    let masters: Vec<&ir::GlyphInstance> = masters.into_iter().collect();
    let interp_height = !masters.is_empty() && masters.iter().all(|m| m.height.is_some());
    let interp_vert_origin =
        !masters.is_empty() && masters.iter().all(|m| m.vertical_origin.is_some());

    scratch.masters_flat.clear();
    let mut stride: Option<usize> = None;
    for master in masters {
        let before = scratch.masters_flat.len();
        append_glyph_interpolation_values(
            glyph_name,
            master,
            template,
            interp_height,
            interp_vert_origin,
            &mut scratch.masters_flat,
        )?;
        stride.get_or_insert(scratch.masters_flat.len() - before);
    }

    let stride = stride.unwrap_or(0);
    scratch.out_vals.resize(stride, 0.0);
    let mut out = Vec::with_capacity(target_weights.len());
    for weights in target_weights {
        scratch.out_vals.fill(0.0);
        for &(master_idx, weight) in weights {
            let src = &scratch.masters_flat[master_idx * stride..(master_idx + 1) * stride];
            for (dst, &v) in scratch.out_vals.iter_mut().zip(src) {
                *dst += v * weight;
            }
        }
        out.push(rebuild_glyph_instance(
            template,
            &scratch.out_vals,
            interp_height,
            interp_vert_origin,
        )?);
    }
    Ok(out)
}

fn append_glyph_interpolation_values(
    glyph_name: &str,
    inst: &ir::GlyphInstance,
    template: &ir::GlyphInstance,
    interp_height: bool,
    interp_vert_origin: bool,
    values: &mut Vec<f64>,
) -> Result<()> {
    if inst.contours.len() != template.contours.len() {
        return Err(Error::Synth(format!(
            "Incompatible contour count in '{glyph_name}': {} vs {}",
            inst.contours.len(),
            template.contours.len(),
        )));
    }
    for (contour, template_contour) in inst.contours.iter().zip(&template.contours) {
        let (elements, template_elements) = (contour.elements(), template_contour.elements());
        if elements.len() != template_elements.len() {
            return Err(Error::Synth(format!(
                "Incompatible contour segments in '{glyph_name}'"
            )));
        }
        for (&el, template_el) in elements.iter().zip(template_elements) {
            if std::mem::discriminant(&el) != std::mem::discriminant(template_el) {
                return Err(Error::Synth(format!(
                    "Incompatible contour segments in '{glyph_name}'"
                )));
            }
            match el {
                PathEl::MoveTo(p0) | PathEl::LineTo(p0) => values.extend_from_slice(&[p0.x, p0.y]),
                PathEl::QuadTo(p0, p1) => values.extend_from_slice(&[p0.x, p0.y, p1.x, p1.y]),
                PathEl::CurveTo(p0, p1, p2) => {
                    values.extend_from_slice(&[p0.x, p0.y, p1.x, p1.y, p2.x, p2.y]);
                }
                PathEl::ClosePath => {}
            }
        }
    }
    values.push(inst.width);
    if interp_height {
        values.push(inst.height.unwrap_or(0.0));
    }
    if interp_vert_origin {
        values.push(inst.vertical_origin.unwrap_or(0.0));
    }
    Ok(())
}

fn rebuild_glyph_instance(
    template: &ir::GlyphInstance,
    vals: &[f64],
    interp_height: bool,
    interp_vert_origin: bool,
) -> Result<ir::GlyphInstance> {
    let mut cursor = vals.iter().copied();
    let mut contours = Vec::with_capacity(template.contours.len());
    for contour in &template.contours {
        let elements = contour.elements();
        let mut els = Vec::with_capacity(elements.len());
        for el in elements {
            els.push(match el {
                PathEl::MoveTo(_) => PathEl::MoveTo(next_point(&mut cursor)?),
                PathEl::LineTo(_) => PathEl::LineTo(next_point(&mut cursor)?),
                PathEl::QuadTo(_, _) => {
                    PathEl::QuadTo(next_point(&mut cursor)?, next_point(&mut cursor)?)
                }
                PathEl::CurveTo(_, _, _) => PathEl::CurveTo(
                    next_point(&mut cursor)?,
                    next_point(&mut cursor)?,
                    next_point(&mut cursor)?,
                ),
                PathEl::ClosePath => PathEl::ClosePath,
            });
        }
        contours.push(BezPath::from_vec(els));
    }

    let width = cursor
        .next()
        .ok_or_else(|| Error::Synth("Insufficient interpolation values".into()))?
        + 0.0;
    let height = if interp_height {
        Some(
            cursor
                .next()
                .ok_or_else(|| Error::Synth("Insufficient interpolation values".into()))?
                + 0.0,
        )
    } else {
        template.height
    };
    let vertical_origin = if interp_vert_origin {
        Some(
            cursor
                .next()
                .ok_or_else(|| Error::Synth("Insufficient interpolation values".into()))?
                + 0.0,
        )
    } else {
        template.vertical_origin
    };
    if cursor.next().is_some() {
        return Err(Error::Synth("Unconsumed interpolation values".into()));
    }

    Ok(ir::GlyphInstance {
        width,
        height,
        vertical_origin,
        contours,
        components: Vec::new(),
    })
}

fn next_point(cursor: &mut impl Iterator<Item = f64>) -> Result<Point> {
    let (Some(x), Some(y)) = (cursor.next(), cursor.next()) else {
        return Err(Error::Synth("Insufficient interpolation values".into()));
    };
    Ok(Point::new(x + 0.0, y + 0.0))
}

fn to_fitted_normalized_location(axes: &Axes, design_loc: &DesignLocation) -> NormalizedLocation {
    axes.iter()
        .map(|axis| {
            let coord = design_loc
                .get(axis.tag)
                .map_or_else(NormalizedCoord::default, |val| {
                    val.to_normalized(&axis.converter)
                });
            (axis.tag, coord)
        })
        .collect()
}

fn is_default_design_location(axes: &Axes, design_loc: &DesignLocation, epsilon: f64) -> bool {
    axes.iter().all(|axis| {
        design_loc.get(axis.tag).is_none_or(|val| {
            let default = axis.default.to_design(&axis.converter).to_f64();
            (val.to_f64() - default).abs() <= epsilon
        })
    })
}

/// Returns `true` if `a` and `b` cover the same axis tags within [`LOCATION_EPSILON`].
pub(crate) fn locations_equal(a: &DesignLocation, b: &DesignLocation) -> bool {
    a.iter().count() == b.iter().count()
        && a.iter().all(|(&tag, av)| {
            b.get(tag)
                .is_some_and(|bv| (av.to_f64() - bv.to_f64()).abs() <= LOCATION_EPSILON)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::{AxisConfig, InstanceLocation, SpaceMapping, to_ir_axes};
    use fontdrasil::coords::DesignCoord;

    fn loc(pairs: &[(Tag, f64)]) -> DesignLocation {
        pairs
            .iter()
            .map(|&(t, v)| (t, DesignCoord::new(v)))
            .collect()
    }

    fn axis(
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

    fn rect_instance(inset: f64, width: f64) -> ir::GlyphInstance {
        let mut path = BezPath::new();
        path.move_to((inset, inset));
        path.line_to((960.0 - inset, inset));
        path.line_to((960.0 - inset, 960.0 - inset));
        path.line_to((inset, 960.0 - inset));
        path.close_path();
        ir::GlyphInstance {
            width,
            height: Some(0.0),
            vertical_origin: None,
            contours: vec![path],
            components: Vec::new(),
        }
    }

    fn first_x(inst: &ir::GlyphInstance) -> f64 {
        match inst.contours[0].elements()[0] {
            PathEl::MoveTo(p) => p.x,
            other => panic!("expected MoveTo, got {other:?}"),
        }
    }

    #[test]
    fn test_prepare_synth_sparse_mappings_match_full_mappings() {
        let fill = Tag::new(b"FILL");
        let grad = Tag::new(b"GRAD");
        let opsz = Tag::new(b"opsz");
        let wght = Tag::new(b"wght");
        let base_axes = vec![
            axis(
                "FILL",
                "Fill",
                0.0,
                0.0,
                1.0,
                vec![[0.0, 0.0], [1.0, 100.0]],
            ),
            axis("GRAD", "Grade", -50.0, 0.0, 200.0, vec![]),
            axis("ROND", "Roundness", 0.0, 50.0, 100.0, vec![]),
            axis("opsz", "Optical Size", 20.0, 24.0, 48.0, vec![]),
            axis(
                "wght",
                "Weight",
                100.0,
                400.0,
                700.0,
                vec![[100.0, 28.0], [400.0, 80.0], [700.0, 126.0]],
            ),
        ];

        let mut full_space = FontSpace {
            axes: base_axes.clone(),
            mappings: vec![
                SpaceMapping {
                    name: "Thin 48pt".into(),
                    input: loc(&[(fill, 0.0), (grad, 0.0), (opsz, 48.0), (wght, 28.0)]),
                    output: loc(&[(fill, 0.0), (grad, 0.0), (opsz, 31.2), (wght, 28.0)]),
                },
                SpaceMapping {
                    name: "Bold 48pt Filled".into(),
                    input: loc(&[(fill, 100.0), (grad, 0.0), (opsz, 48.0), (wght, 126.0)]),
                    output: loc(&[(fill, 100.0), (grad, 0.0), (opsz, 48.0), (wght, 114.5)]),
                },
            ],
            ..FontSpace::default()
        };
        let mut sparse_space = FontSpace {
            axes: base_axes,
            mappings: vec![
                SpaceMapping {
                    name: "Thin 48pt".into(),
                    input: loc(&[(opsz, 48.0), (wght, 28.0)]),
                    output: loc(&[(opsz, 31.2)]),
                },
                SpaceMapping {
                    name: "Bold 48pt Filled".into(),
                    input: loc(&[(fill, 100.0), (opsz, 48.0), (wght, 126.0)]),
                    output: loc(&[(wght, 114.5)]),
                },
            ],
            ..FontSpace::default()
        };

        let full_specs = prepare_synth_space_in_memory(&mut full_space).unwrap();
        let sparse_specs = prepare_synth_space_in_memory(&mut sparse_space).unwrap();

        assert_eq!(full_specs.len(), 2);
        assert_eq!(sparse_specs.len(), 2);
        for (a, b) in full_specs.iter().zip(&sparse_specs) {
            assert!(locations_equal(a, b), "{a:?} != {b:?}");
        }
        assert_eq!(full_space.sources.len(), 2);
        assert_eq!(sparse_space.sources.len(), 2);
        for (sa, sb) in full_space.sources.iter().zip(&sparse_space.sources) {
            assert_eq!(sa.pool_idx, sb.pool_idx);
            assert_eq!(sa.style_name, sb.style_name);
            assert!(locations_equal(&sa.location, &sb.location));
        }
    }

    #[test]
    fn test_variation_model_corner_interpolation_and_sparse_fallback() {
        let fill = Tag::new(b"FILL");
        let opsz = Tag::new(b"opsz");
        let wght = Tag::new(b"wght");
        let axes = to_ir_axes(&[
            axis(
                "FILL",
                "Fill",
                0.0,
                0.0,
                1.0,
                vec![[0.0, 0.0], [1.0, 100.0]],
            ),
            axis("opsz", "Optical Size", 20.0, 24.0, 48.0, vec![]),
            axis(
                "wght",
                "Weight",
                100.0,
                400.0,
                700.0,
                vec![[100.0, 28.0], [400.0, 80.0], [700.0, 126.0]],
            ),
        ])
        .unwrap();

        let source_locs = vec![
            loc(&[(fill, 0.0), (opsz, 24.0), (wght, 80.0)]),
            loc(&[(fill, 0.0), (opsz, 24.0), (wght, 126.0)]),
            loc(&[(fill, 0.0), (opsz, 48.0), (wght, 80.0)]),
            loc(&[(fill, 100.0), (opsz, 24.0), (wght, 80.0)]),
            loc(&[(fill, 100.0), (opsz, 24.0), (wght, 126.0)]),
            loc(&[(fill, 100.0), (opsz, 48.0), (wght, 80.0)]),
        ];
        let targets = vec![
            loc(&[(fill, 0.0), (opsz, 48.0), (wght, 114.5)]),
            loc(&[(fill, 100.0), (opsz, 48.0), (wght, 114.5)]),
        ];

        let plan = build_synth_variation_plan(&axes, &source_locs, &targets).unwrap();
        let masters = vec![
            Some(rect_instance(100.0, 960.0)),
            Some(rect_instance(140.0, 960.0)),
            Some(rect_instance(120.0, 960.0)),
            Some(rect_instance(200.0, 960.0)),
            Some(rect_instance(260.0, 960.0)),
            Some(rect_instance(252.0, 960.0)),
        ];
        let mut scratch = SynthScratch::default();
        let synth = execute_schedule_for_masters(&plan, "test", &masters, &mut scratch).unwrap();
        assert_eq!(synth.len(), 2);
        assert!((first_x(&synth[0]) - 150.0).abs() < 1e-9);
        assert!((first_x(&synth[1]) - 297.0).abs() < 1e-9);
        assert_eq!(synth[0].height, Some(0.0));

        let mut sparse = masters.clone();
        sparse[4] = None;
        let synth_sparse =
            execute_schedule_for_masters(&plan, "test", &sparse, &mut scratch).unwrap();
        assert!((first_x(&synth_sparse[1]) - 282.0).abs() < 1e-9);
    }

    #[test]
    fn test_prepare_synth_dedupes_by_remap_and_reuses_shared_sample_pool_idx() {
        let opsz = Tag::new(b"opsz");
        let wght = Tag::new(b"wght");
        let axes = vec![
            axis("opsz", "Optical Size", 20.0, 24.0, 48.0, vec![]),
            axis(
                "wght",
                "Weight",
                100.0,
                400.0,
                700.0,
                vec![[100.0, 28.0], [400.0, 80.0], [700.0, 126.0]],
            ),
        ];

        let mut space = FontSpace {
            axes,
            sources: vec![SourceLocation {
                pool_idx: 0,
                style_name: "Regular".into(),
                location: loc(&[(opsz, 24.0), (wght, 80.0)]),
            }],
            instances: vec![InstanceLocation {
                name: "Clamp A".into(),
                location: loc(&[(opsz, 24.0), (wght, 80.0)]),
            }],
            mappings: vec![
                SpaceMapping {
                    name: "Clamp A".into(),
                    input: loc(&[(opsz, 48.0), (wght, 126.0)]),
                    output: loc(&[(opsz, 24.0), (wght, 80.0)]),
                },
                SpaceMapping {
                    name: "Clamp B".into(),
                    input: loc(&[(opsz, 20.0), (wght, 126.0)]),
                    output: loc(&[(opsz, 24.0), (wght, 80.0)]),
                },
                SpaceMapping {
                    name: "Duplicate Corner".into(),
                    input: loc(&[(opsz, 48.0), (wght, 126.0)]),
                    output: loc(&[(opsz, 48.0), (wght, 100.0)]),
                },
                SpaceMapping {
                    name: "Overwrites Authored".into(),
                    input: loc(&[(opsz, 24.0), (wght, 80.0)]),
                    output: loc(&[(opsz, 48.0), (wght, 100.0)]),
                },
            ],
            ..FontSpace::default()
        };

        let specs = prepare_synth_space_in_memory(&mut space).unwrap();
        assert_eq!(specs.len(), 1, "shared sample point should synthesize once");
        assert!(locations_equal(
            &specs[0],
            &loc(&[(opsz, 24.0), (wght, 80.0)])
        ));

        assert_eq!(
            space.sources.len(),
            3,
            "1 authored + 2 unique remapped corners"
        );
        assert_eq!(space.sources[1].style_name, "Clamp A");
        assert_eq!(space.sources[1].pool_idx, 1);
        assert!(locations_equal(
            &space.sources[1].location,
            &loc(&[(opsz, 48.0), (wght, 126.0)])
        ));

        assert_eq!(space.sources[2].style_name, "Clamp B");
        assert_eq!(
            space.sources[2].pool_idx, 1,
            "reuses pool_idx for identical sample location"
        );
        assert!(locations_equal(
            &space.sources[2].location,
            &loc(&[(opsz, 20.0), (wght, 126.0)])
        ));
    }

    #[test]
    fn test_execute_rejects_incompatible_contours_and_missing_axes_default_to_zero() {
        let opsz = Tag::new(b"opsz");
        let wght = Tag::new(b"wght");
        let axes = to_ir_axes(&[
            axis("opsz", "Optical Size", 20.0, 24.0, 48.0, vec![]),
            axis("wght", "Weight", 100.0, 400.0, 700.0, vec![]),
        ])
        .unwrap();

        let source_locs = vec![loc(&[(wght, 400.0)]), loc(&[(wght, 700.0)])];
        let targets = vec![loc(&[(wght, 550.0)]), loc(&[(opsz, 24.0), (wght, 550.0)])];
        let plan = build_synth_variation_plan(&axes, &source_locs, &targets).unwrap();

        let mut scratch = SynthScratch::default();
        let mut m0 = rect_instance(100.0, 960.0);
        m0.height = Some(800.0);
        m0.vertical_origin = Some(700.0);
        let mut m1 = rect_instance(200.0, 1000.0);
        m1.height = Some(1000.0);
        m1.vertical_origin = Some(900.0);
        let compatible = vec![Some(m0), Some(m1)];
        let out = execute_schedule_for_masters(&plan, "ok", &compatible, &mut scratch).unwrap();
        assert!((first_x(&out[0]) - 150.0).abs() < 1e-9);
        assert!((out[0].width - 980.0).abs() < 1e-9);
        assert!((out[0].height.unwrap() - 900.0).abs() < 1e-9);
        assert!((out[0].vertical_origin.unwrap() - 800.0).abs() < 1e-9);
        assert_eq!(first_x(&out[0]), first_x(&out[1]));
        assert_eq!(out[0].width, out[1].width);

        let mismatched = vec![
            Some(rect_instance(100.0, 960.0)),
            Some(ir::GlyphInstance {
                width: 960.0,
                height: None,
                vertical_origin: None,
                contours: Vec::new(),
                components: Vec::new(),
            }),
        ];
        assert!(execute_schedule_for_masters(&plan, "bad", &mismatched, &mut scratch).is_err());
    }

    #[test]
    fn test_synth_requires_origin_when_multiple_sources_and_matches_within_epsilon() {
        let wght = Tag::new(b"wght");
        let axes = to_ir_axes(&[axis("wght", "Weight", 100.0, 400.0, 700.0, vec![])]).unwrap();
        let target = vec![loc(&[(wght, 400.0)])];

        // Straddling and one-sided multi-source sets without an origin master must fail.
        assert!(matches!(
            build_synth_variation_plan(
                &axes,
                &[loc(&[(wght, 100.0)]), loc(&[(wght, 700.0)])],
                &target
            ),
            Err(Error::Synth(_))
        ));
        assert!(matches!(
            build_synth_variation_plan(
                &axes,
                &[loc(&[(wght, 550.0)]), loc(&[(wght, 700.0)])],
                &target
            ),
            Err(Error::Synth(_))
        ));

        // Single authored master at origin remains supported.
        let single_plan =
            build_synth_variation_plan(&axes, &[loc(&[(wght, 400.0)])], &[loc(&[(wght, 700.0)])])
                .unwrap();
        let mut scratch = SynthScratch::default();
        let single_out = execute_schedule_for_masters(
            &single_plan,
            "single",
            &[Some(rect_instance(120.0, 960.0))],
            &mut scratch,
        )
        .unwrap();
        assert_eq!(first_x(&single_out[0]), 120.0);

        // Near-default master within LOCATION_EPSILON snaps to origin and interpolates.
        let near_plan = build_synth_variation_plan(
            &axes,
            &[loc(&[(wght, 400.0 + 5e-10)]), loc(&[(wght, 700.0)])],
            &[loc(&[(wght, 550.0)])],
        )
        .unwrap();
        let near_out = execute_schedule_for_masters(
            &near_plan,
            "near",
            &[
                Some(rect_instance(100.0, 960.0)),
                Some(rect_instance(200.0, 960.0)),
            ],
            &mut scratch,
        )
        .unwrap();
        assert!((first_x(&near_out[0]) - 150.0).abs() < 1e-9);

        // Beyond LOCATION_EPSILON is rejected as missing the origin master.
        assert!(matches!(
            build_synth_variation_plan(
                &axes,
                &[loc(&[(wght, 400.0 + 1e-6)]), loc(&[(wght, 700.0)])],
                &[loc(&[(wght, 550.0)])],
            ),
            Err(Error::Synth(_))
        ));

        // Sparse glyph missing the origin master with 2+ remaining masters fails cleanly.
        let full_plan = build_synth_variation_plan(
            &axes,
            &[
                loc(&[(wght, 100.0)]),
                loc(&[(wght, 400.0)]),
                loc(&[(wght, 700.0)]),
            ],
            &[loc(&[(wght, 550.0)])],
        )
        .unwrap();
        assert!(matches!(
            execute_schedule_for_masters(
                &full_plan,
                "sparse_no_origin",
                &[
                    Some(rect_instance(50.0, 960.0)),
                    None,
                    Some(rect_instance(200.0, 960.0)),
                ],
                &mut scratch,
            ),
            Err(Error::Synth(_))
        ));
    }

    #[test]
    fn test_synth_snaps_all_near_default_masters_and_prefers_exact() {
        let wght = Tag::new(b"wght");
        let axes = to_ir_axes(&[axis("wght", "Weight", 100.0, 400.0, 700.0, vec![])]).unwrap();
        let mut scratch = SynthScratch::default();

        // Two near-default masters alone collapse to one unique source without ~6e11 extrapolation.
        for (label, w0, w1, expected_x, expected_idx) in [
            (
                "identical_near_only",
                400.0 + 5e-10,
                400.0 + 5e-10,
                100.0,
                0,
            ),
            ("distinct_near_only", 400.0 + 2e-10, 400.0 + 8e-10, 100.0, 0),
            ("near_then_exact_only", 400.0 + 2e-10, 400.0, 40.0, 1),
        ] {
            let plan = build_synth_variation_plan(
                &axes,
                &[loc(&[(wght, w0)]), loc(&[(wght, w1)])],
                &[loc(&[(wght, 700.0)])],
            )
            .unwrap();
            assert_eq!(plan.default_master_idx, expected_idx, "{label}");
            assert!(
                plan.authored_locs
                    .iter()
                    .all(NormalizedLocation::is_default)
            );
            let out = execute_schedule_for_masters(
                &plan,
                label,
                &[
                    Some(rect_instance(100.0, 960.0)),
                    Some(rect_instance(40.0, 960.0)),
                ],
                &mut scratch,
            )
            .unwrap();
            assert!(
                (first_x(&out[0]) - expected_x).abs() < 1e-9,
                "{label}: got {}",
                first_x(&out[0])
            );
        }

        // Duplicate near-default or exact+near with a Bold master avoids spurious near-zero tents
        // and selects the exact default when present regardless of order.
        for (label, w0, w1, i0, i1, expected_idx) in [
            (
                "identical_near",
                400.0 + 5e-10,
                400.0 + 5e-10,
                100.0,
                40.0,
                0,
            ),
            (
                "distinct_near",
                400.0 + 2e-10,
                400.0 + 8e-10,
                100.0,
                40.0,
                0,
            ),
            ("near_then_exact", 400.0 + 2e-10, 400.0, 10.0, 100.0, 1),
            ("exact_then_near", 400.0, 400.0 + 5e-10, 100.0, 10.0, 0),
        ] {
            let plan = build_synth_variation_plan(
                &axes,
                &[
                    loc(&[(wght, w0)]),
                    loc(&[(wght, w1)]),
                    loc(&[(wght, 700.0)]),
                ],
                &[loc(&[(wght, 550.0)])],
            )
            .unwrap();
            assert_eq!(plan.default_master_idx, expected_idx, "{label}");
            assert!(plan.authored_locs[0].is_default(), "{label}");
            assert!(plan.authored_locs[1].is_default(), "{label}");
            let out = execute_schedule_for_masters(
                &plan,
                label,
                &[
                    Some(rect_instance(i0, 960.0)),
                    Some(rect_instance(i1, 960.0)),
                    Some(rect_instance(200.0, 960.0)),
                ],
                &mut scratch,
            )
            .unwrap();
            assert!(
                (first_x(&out[0]) - 150.0).abs() < 1e-9,
                "{label}: got {}",
                first_x(&out[0])
            );
        }

        // Sparse fallback also preserves exact-over-near preference when both are present.
        let sparse_plan = build_synth_variation_plan(
            &axes,
            &[
                loc(&[(wght, 400.0 + 2e-10)]),
                loc(&[(wght, 400.0)]),
                loc(&[(wght, 700.0)]),
                loc(&[(wght, 100.0)]),
            ],
            &[loc(&[(wght, 550.0)])],
        )
        .unwrap();
        let sparse_out = execute_schedule_for_masters(
            &sparse_plan,
            "sparse_near_then_exact",
            &[
                Some(rect_instance(10.0, 960.0)),
                Some(rect_instance(100.0, 960.0)),
                Some(rect_instance(200.0, 960.0)),
                None,
            ],
            &mut scratch,
        )
        .unwrap();
        assert!((first_x(&sparse_out[0]) - 150.0).abs() < 1e-9);
    }
}
