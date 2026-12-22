//! Corner/intermediate master synthesis driven by multi-axis mappings and
//! [`fontdrasil::variations::VariationModel`].

use crate::error::{Error, Result};
use crate::space::{FontSpace, SourceLocation, normalize_mappings_for_space};
use crate::tt_convert::CompactGlyph;
use font_types::Tag;
use fontdrasil::coords::{DesignLocation, NormalizedCoord, NormalizedLocation};
use fontdrasil::types::Axes;
use fontdrasil::variations::{RoundingBehaviour, VariationModel};
use fontir::ir;
use std::collections::{HashMap, HashSet};

/// Per-axis design-space tolerance for deduplicating mapping locations and matching near-default
/// dropped axes.
pub(crate) const LOCATION_EPSILON: f64 = 1e-9;

/// Precompiled [`VariationModel`] master weights for synthesizing intermediate masters on demand
/// directly from flat [`CompactGlyph`] coordinate buffers.
#[derive(Clone, Debug)]
pub(crate) struct SynthVariationPlan {
    axis_order: Vec<Tag>,
    authored_locs: Vec<NormalizedLocation>,
    authored_is_default: Vec<bool>,
    default_master_idx: usize,
    synth_locs: Vec<NormalizedLocation>,
    target_weights: Vec<Vec<(usize, f64)>>,
}

/// Borrowed dense weights or freshly compiled sparse weights for one glyph.
enum GlyphWeights<'a> {
    Dense(&'a [Vec<(usize, f64)>]),
    Sparse(Vec<Vec<(usize, f64)>>),
}

impl GlyphWeights<'_> {
    fn as_slice(&self) -> &[Vec<(usize, f64)>] {
        match self {
            Self::Dense(w) => w,
            Self::Sparse(w) => w,
        }
    }
}

/// Validated per-glyph synthesis context ready to materialize any derived master on demand
/// directly from authored [`CompactGlyph`] slices without copying into a flat master matrix.
pub(crate) struct GlyphSynth<'a> {
    masters: Vec<&'a CompactGlyph>,
    template: &'a CompactGlyph,
    weights: GlyphWeights<'a>,
    interp_height: bool,
    interp_vert_origin: bool,
}

impl GlyphSynth<'_> {
    /// Materializes derived master `synth_idx`, reusing `out_coords` across calls for one glyph.
    pub(crate) fn synthesize(
        &self,
        synth_idx: usize,
        out_coords: &mut Vec<f64>,
    ) -> Result<ir::GlyphInstance> {
        let weights = self.weights.as_slice().get(synth_idx).ok_or_else(|| {
            Error::Synth(format!(
                "Synthesized master index {synth_idx} out of bounds (plan has {})",
                self.weights.as_slice().len()
            ))
        })?;
        out_coords.resize(self.template.coords.len(), 0.0);
        out_coords.fill(0.0);

        let mut width = 0.0;
        let mut height = 0.0;
        let mut vertical_origin = 0.0;
        for &(master_idx, weight) in weights {
            let Some(&master) = self.masters.get(master_idx) else {
                return Err(Error::Synth(format!(
                    "Master index {master_idx} out of bounds (have {})",
                    self.masters.len()
                )));
            };
            for (dst, &src) in out_coords.iter_mut().zip(master.coords.iter()) {
                *dst += src * weight;
            }
            width += master.width * weight;
            if self.interp_height {
                height += master.height.unwrap_or(0.0) * weight;
            }
            if self.interp_vert_origin {
                vertical_origin += master.vertical_origin.unwrap_or(0.0) * weight;
            }
        }
        for v in &mut *out_coords {
            *v += 0.0;
        }
        let width = width + 0.0;
        let height = if self.interp_height {
            Some(height + 0.0)
        } else {
            self.template.height
        };
        let vertical_origin = if self.interp_vert_origin {
            Some(vertical_origin + 0.0)
        } else {
            self.template.vertical_origin
        };
        self.template
            .to_instance_with(width, height, vertical_origin, out_coords)
    }
}

/// Precomputes normalized axis-fitted master/target coordinates and sparse linear interpolation
/// weights from [`VariationModel`].
pub(crate) fn build_synth_variation_plan(
    axes: &Axes,
    source_locations: &[DesignLocation],
    target_locations: &[DesignLocation],
) -> Result<SynthVariationPlan> {
    let axis_order = axes.axis_order();
    let authored_locs: Vec<NormalizedLocation> = source_locations
        .iter()
        .map(|m| to_fitted_normalized_location(axes, m))
        .collect();
    let authored_is_default: Vec<bool> = source_locations
        .iter()
        .map(|m| is_exact_default(axes, m))
        .collect();
    let default_master_idx = authored_is_default.iter().position(|&d| d).unwrap_or(0);
    let synth_locs: Vec<NormalizedLocation> = target_locations
        .iter()
        .map(|m| to_fitted_normalized_location(axes, m))
        .collect();
    let source_refs: Vec<&NormalizedLocation> = authored_locs.iter().collect();
    let target_weights =
        compile_weights(&axis_order, &source_refs, &authored_is_default, &synth_locs)?;

    Ok(SynthVariationPlan {
        axis_order,
        authored_locs,
        authored_is_default,
        default_master_idx,
        synth_locs,
        target_weights,
    })
}

/// Validates authored `masters` for `glyph_name` against `plan` and returns a lightweight
/// [`GlyphSynth`] for on-demand master synthesis.
pub(crate) fn prepare_glyph_synth<'a>(
    plan: &'a SynthVariationPlan,
    glyph_name: &str,
    masters: &'a [Option<CompactGlyph>],
) -> Result<GlyphSynth<'a>> {
    if masters.len() != plan.authored_locs.len() {
        return Err(Error::Synth(format!(
            "Master count mismatch in glyph '{glyph_name}': expected {}, got {}",
            plan.authored_locs.len(),
            masters.len(),
        )));
    }

    let (present_masters, template, weights) = if masters.iter().all(Option::is_some)
        && let Some(template) = masters
            .get(plan.default_master_idx)
            .and_then(Option::as_ref)
    {
        (
            masters.iter().flatten().collect::<Vec<_>>(),
            template,
            GlyphWeights::Dense(&plan.target_weights),
        )
    } else {
        // Sparse fallback when a glyph is defined only in a subset of masters.
        let mut present_locs = Vec::with_capacity(masters.len());
        let mut present_is_default = Vec::with_capacity(masters.len());
        let mut present_masters = Vec::with_capacity(masters.len());
        let mut template = None;
        for ((slot, loc), &is_def) in masters
            .iter()
            .zip(&plan.authored_locs)
            .zip(&plan.authored_is_default)
        {
            if let Some(m) = slot.as_ref() {
                if template.is_none() && is_def {
                    template = Some(m);
                }
                present_locs.push(loc);
                present_is_default.push(is_def);
                present_masters.push(m);
            }
        }
        let Some(template) = template.or_else(|| present_masters.first().copied()) else {
            return Err(Error::Synth(format!(
                "No authored masters found for '{glyph_name}'"
            )));
        };
        let sub_weights = compile_weights(
            &plan.axis_order,
            &present_locs,
            &present_is_default,
            &plan.synth_locs,
        )?;
        (present_masters, template, GlyphWeights::Sparse(sub_weights))
    };

    for master in &present_masters {
        if master.tags != template.tags || master.coords.len() != template.coords.len() {
            return Err(Error::Synth(format!(
                "Incompatible contours in '{glyph_name}'"
            )));
        }
    }

    let interp_height =
        !present_masters.is_empty() && present_masters.iter().all(|m| m.height.is_some());
    let interp_vert_origin =
        !present_masters.is_empty() && present_masters.iter().all(|m| m.vertical_origin.is_some());

    Ok(GlyphSynth {
        masters: present_masters,
        template,
        weights,
        interp_height,
        interp_vert_origin,
    })
}

/// Eagerly validates authored `masters` against `plan` during pool loading so contour or sparse
/// master errors fail fast before `fontc` runs.
pub(crate) fn validate_masters_for_synth(
    plan: &SynthVariationPlan,
    glyph_name: &str,
    masters: &[Option<CompactGlyph>],
) -> Result<()> {
    prepare_glyph_synth(plan, glyph_name, masters).map(|_| ())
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
        let pool_idx = if let Some(existing_idx) = synth_locs
            .iter()
            .position(|loc| locations_equal(loc, &entry.output))
        {
            base_pool_idx + existing_idx
        } else {
            let idx = base_pool_idx + synth_locs.len();
            synth_locs.push(entry.output);
            idx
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
    is_default: &[bool],
    target_locs: &[NormalizedLocation],
) -> Result<Vec<Vec<(usize, f64)>>> {
    if source_locs.is_empty() {
        return Err(Error::Synth("No source master locations provided".into()));
    }

    let mut seen_refs: HashSet<&NormalizedLocation> = HashSet::with_capacity(source_locs.len());
    let unique_sources: Vec<(usize, &NormalizedLocation)> = source_locs
        .iter()
        .enumerate()
        .filter(|&(_, &loc)| seen_refs.insert(loc))
        .map(|(idx, &loc)| (idx, loc))
        .collect();
    if unique_sources.len() == 1 {
        return Ok(vec![vec![(unique_sources[0].0, 1.0)]; target_locs.len()]);
    }
    if !is_default.iter().any(|&d| d) {
        return Err(Error::Synth(
            "Cannot synthesize masters without a source master at the default location".into(),
        ));
    }

    let model = VariationModel::new_extrapolating(
        seen_refs.into_iter().cloned().collect(),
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
            let weights = model.interpolate_from_deltas(target, &basis_deltas);
            if weights.iter().any(|w| !w.is_finite()) {
                return Err(Error::Synth(format!(
                    "Non-finite interpolation weight for synthesized location {target:?}"
                )));
            }
            let sparse: Vec<(usize, f64)> = weights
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

/// Checks exact design-space equality against `axes`'s defaults (avoiding `f64` rounding of
/// sub-ULP off-default values like `-1e-15` to normalized `0.0`).
fn is_exact_default(axes: &Axes, design_loc: &DesignLocation) -> bool {
    axes.iter().all(|axis| {
        design_loc
            .get(axis.tag)
            .is_none_or(|val| val.to_f64() == axis.default.to_design(&axis.converter).to_f64())
    })
}

/// Returns `true` if `a` and `b` cover the same axis tags within [`LOCATION_EPSILON`].
fn locations_equal(a: &DesignLocation, b: &DesignLocation) -> bool {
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
    use kurbo::{BezPath, PathEl};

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

    fn rect_compact(inset: f64, width: f64) -> CompactGlyph {
        let mut path = BezPath::new();
        path.move_to((inset, inset));
        path.line_to((960.0 - inset, inset));
        path.line_to((960.0 - inset, 960.0 - inset));
        path.line_to((inset, 960.0 - inset));
        path.close_path();
        CompactGlyph::from_contours(width, Some(0.0), None, &[path])
    }

    fn synth_all(
        plan: &SynthVariationPlan,
        glyph_name: &str,
        masters: &[Option<CompactGlyph>],
    ) -> Result<Vec<ir::GlyphInstance>> {
        let prepared = prepare_glyph_synth(plan, glyph_name, masters)?;
        let mut out_coords = Vec::new();
        (0..plan.synth_locs.len())
            .map(|i| prepared.synthesize(i, &mut out_coords))
            .collect()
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
            Some(rect_compact(100.0, 960.0)),
            Some(rect_compact(140.0, 960.0)),
            Some(rect_compact(120.0, 960.0)),
            Some(rect_compact(200.0, 960.0)),
            Some(rect_compact(260.0, 960.0)),
            Some(rect_compact(252.0, 960.0)),
        ];
        let synth = synth_all(&plan, "test", &masters).unwrap();
        assert_eq!(synth.len(), 2);
        assert!((first_x(&synth[0]) - 150.0).abs() < 1e-9);
        assert!((first_x(&synth[1]) - 297.0).abs() < 1e-9);
        assert_eq!(synth[0].height, Some(0.0));

        let mut sparse = masters.clone();
        sparse[4] = None;
        let synth_sparse = synth_all(&plan, "test", &sparse).unwrap();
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

        let mut m0 = rect_compact(100.0, 960.0);
        m0.height = Some(800.0);
        m0.vertical_origin = Some(700.0);
        let mut m1 = rect_compact(200.0, 1000.0);
        m1.height = Some(1000.0);
        m1.vertical_origin = Some(900.0);
        let compatible = vec![Some(m0), Some(m1)];
        let out = synth_all(&plan, "ok", &compatible).unwrap();
        assert!((first_x(&out[0]) - 150.0).abs() < 1e-9);
        assert!((out[0].width - 980.0).abs() < 1e-9);
        assert!((out[0].height.unwrap() - 900.0).abs() < 1e-9);
        assert!((out[0].vertical_origin.unwrap() - 800.0).abs() < 1e-9);
        assert_eq!(first_x(&out[0]), first_x(&out[1]));
        assert_eq!(out[0].width, out[1].width);

        let mismatched = vec![
            Some(rect_compact(100.0, 960.0)),
            Some(CompactGlyph {
                width: 960.0,
                ..CompactGlyph::default()
            }),
        ];
        assert!(validate_masters_for_synth(&plan, "bad", &mismatched).is_err());
    }

    #[test]
    fn test_synth_requires_exact_origin_when_multiple_sources() {
        let wght = Tag::new(b"wght");
        let axes = to_ir_axes(&[axis("wght", "Weight", 100.0, 400.0, 700.0, vec![])]).unwrap();
        let target = vec![loc(&[(wght, 400.0)])];

        // Straddling, one-sided, and slightly off-default multi-source sets must fail.
        for bad in [
            [loc(&[(wght, 100.0)]), loc(&[(wght, 700.0)])],
            [loc(&[(wght, 550.0)]), loc(&[(wght, 700.0)])],
            [loc(&[(wght, 400.0 + 5e-10)]), loc(&[(wght, 700.0)])],
        ] {
            assert!(matches!(
                build_synth_variation_plan(&axes, &bad, &target),
                Err(Error::Synth(_))
            ));
        }
        // Sub-ULP off-default values that round to normalized 0.0 (e.g. -1e-15 on [-50, 0, 200])
        // are also rejected as missing an exact default master.
        let grad = Tag::new(b"GRAD");
        let grad_axes = to_ir_axes(&[axis("GRAD", "Grade", -50.0, 0.0, 200.0, vec![])]).unwrap();
        assert!(matches!(
            build_synth_variation_plan(
                &grad_axes,
                &[loc(&[(grad, -1e-15)]), loc(&[(grad, 200.0)])],
                &[loc(&[(grad, 100.0)])],
            ),
            Err(Error::Synth(_))
        ));

        // Single authored master at origin remains supported.
        let single_plan =
            build_synth_variation_plan(&axes, &[loc(&[(wght, 400.0)])], &[loc(&[(wght, 700.0)])])
                .unwrap();
        let single_out =
            synth_all(&single_plan, "single", &[Some(rect_compact(120.0, 960.0))]).unwrap();
        assert_eq!(first_x(&single_out[0]), 120.0);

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
            validate_masters_for_synth(
                &full_plan,
                "sparse_no_origin",
                &[
                    Some(rect_compact(50.0, 960.0)),
                    None,
                    Some(rect_compact(200.0, 960.0)),
                ],
            ),
            Err(Error::Synth(_))
        ));
    }
}
