//! The design space: its axes, and the masters drawn or derived on them.

use crate::space::SpaceMapping;
use crate::{Error, Result};
use fontdrasil::coords::{DesignCoord, DesignLocation, NormalizedLocation};
use fontdrasil::types::{Axes, Axis};
use fontdrasil::variations::{RoundingBehaviour, VariationModel};
use glyphs_reader::Font;
use std::collections::HashSet;

/// The design space of a source.
#[derive(Debug)]
pub(crate) struct DesignSpace {
    pub axes: Axes,
    /// The masters of the source, followed by one for every mapping of the manifest.
    pub masters: Vec<Master>,
    /// Index of the master at the default location.
    pub default_master: usize,
}

/// A drawing at `location`, as a weighted sum of masters of the source.
#[derive(Debug)]
pub(crate) struct Master {
    pub location: DesignLocation,
    pub weights: Vec<(usize, f64)>,
}

impl DesignSpace {
    pub(crate) fn new(font: &Font, axes: &Axes, mappings: &[SpaceMapping]) -> Result<Self> {
        let default = axes
            .iter()
            .map(|axis| (axis.tag, default_of(axis)))
            .collect();
        let drawn: Vec<_> = (font.masters.iter())
            .map(|master| design_location(axes, &master.axes_values))
            .collect();
        let default_master = (drawn.iter().position(|location| *location == default))
            .ok_or_else(|| Error::InvalidSource("no master at the axis defaults".to_owned()))?;
        let (mapped, sampled): (Vec<_>, Vec<_>) = mappings
            .iter()
            .map(|mapping| {
                let input = locate(axes, &mapping.input, &default);
                let output = locate(axes, &mapping.output, &input);
                (input, output)
            })
            .unzip();

        let masters = (font.masters.iter()).map(|master| format!("master '{}'", master.name));
        let mapping_names = mappings
            .iter()
            .map(|mapping| format!("mapping '{}'", mapping.name));
        let mut seen = HashSet::new();
        for (name, location) in masters
            .chain(mapping_names)
            .zip(drawn.iter().chain(&mapped))
        {
            if let Some(axis) = axes.iter().find(|axis| !is_in_range(axis, location)) {
                let tag = axis.tag;
                return Err(Error::InvalidConfig(format!(
                    "{name} is outside the range of axis '{tag}'"
                )));
            }
            if !seen.insert(location) {
                return Err(Error::InvalidConfig(format!(
                    "{name} has the same location as another master"
                )));
            }
        }

        let weights = interpolation_weights(axes, &drawn, &sampled)?;
        let drawn = (drawn.into_iter().enumerate()).map(|(i, location)| Master {
            location,
            weights: vec![(i, 1.0)],
        });
        let derived = (mapped.into_iter().zip(weights)).map(|(location, mut weights)| {
            // The order of a sum can change how it rounds. It should not depend on the order of
            // the masters in the source.
            weights.sort_by_key(|(i, _)| &font.masters[*i].name);
            Master { location, weights }
        });
        Ok(Self {
            masters: drawn.chain(derived).collect(),
            axes: axes.clone(),
            default_master,
        })
    }

    /// Whether `location` is at the default of every axis that is not in `axes`.
    pub(crate) fn is_on(&self, axes: &Axes, location: &DesignLocation) -> bool {
        (self.axes.iter())
            .filter(|axis| !axes.contains(&axis.tag))
            .all(|axis| location.get(axis.tag) == Some(default_of(axis)))
    }
}

/// The location that a master or instance gives as one value per axis.
pub(crate) fn design_location(axes: &Axes, values: &[impl Copy + Into<f64>]) -> DesignLocation {
    (axes.iter().zip(values))
        .map(|(axis, &value)| (axis.tag, DesignCoord::new(value.into())))
        .collect()
}

/// Normalizes `location`, leaving out what is not in `axes`.
pub(crate) fn normalize(axes: &Axes, location: &DesignLocation) -> NormalizedLocation {
    (axes.iter())
        .filter_map(|axis| {
            let coord = location.get(axis.tag)?;
            Some((axis.tag, coord.to_normalized(&axis.converter)))
        })
        .collect()
}

fn default_of(axis: &Axis) -> DesignCoord {
    axis.default.to_design(&axis.converter)
}

/// Whether a master at `location` fits on `axis`. Fonts do not have axes with a single value, so
/// masters can be anywhere on them.
fn is_in_range(axis: &Axis, location: &DesignLocation) -> bool {
    // The values of the source can go down while the ones of the axis go up.
    let [a, b] = [axis.min, axis.max].map(|end| end.to_design(&axis.converter));
    let range = a.min(b)..=a.max(b);
    axis.is_point() || location.get(axis.tag).is_none_or(|at| range.contains(&at))
}

/// Fills in the axes that `coords` omits from `rest`.
fn locate(axes: &Axes, coords: &DesignLocation, rest: &DesignLocation) -> DesignLocation {
    (axes.iter())
        .filter_map(|axis| {
            let coord = coords.get(axis.tag);
            Some((axis.tag, coord.or(rest.get(axis.tag))?))
        })
        .collect()
}

/// How much each of the `drawn` masters contributes to the interpolated drawing at each location.
fn interpolation_weights(
    axes: &Axes,
    drawn: &[DesignLocation],
    locations: &[DesignLocation],
) -> Result<Vec<Vec<(usize, f64)>>> {
    let drawn: Vec<_> = drawn
        .iter()
        .map(|location| normalize(axes, location))
        .collect();
    let model =
        VariationModel::new_extrapolating(drawn.iter().cloned().collect(), axes.axis_order());
    // Interpolating the identity matrix gives the weights themselves.
    let identity = (drawn.iter().enumerate())
        .map(|(i, location)| {
            let row = (0..drawn.len()).map(|j| if i == j { 1.0 } else { 0.0 });
            (location.clone(), row.collect())
        })
        .collect();
    let deltas = (model.deltas_with_rounding(&identity, RoundingBehaviour::None))
        .map_err(|e| Error::InvalidSource(format!("cannot interpolate the masters: {e}")))?;
    Ok((locations.iter())
        .map(|location| {
            let weights: Vec<f64> =
                model.interpolate_from_deltas(&normalize(axes, location), &deltas);
            (weights.into_iter().enumerate())
                .filter(|(_, weight)| *weight != 0.0)
                .collect()
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::{AxisConfig, to_ir_axes};
    use crate::testing::{font, source, squares};
    use fontdrasil::types::Tag;

    fn axis(tag: &str, min: f64, default: f64, max: f64, map: &[[f64; 2]]) -> AxisConfig {
        AxisConfig {
            tag: tag.to_owned(),
            name: tag.to_owned(),
            min,
            default,
            max,
            map: map.to_vec(),
            stat: Vec::new(),
        }
    }

    fn default_axes() -> Axes {
        to_ir_axes(&[
            axis("FILL", 0.0, 0.0, 1.0, &[[0.0, 0.0], [1.0, 100.0]]),
            axis("wght", 400.0, 400.0, 700.0, &[]),
        ])
        .unwrap()
    }

    fn loc(pairs: &[(&[u8; 4], f64)]) -> DesignLocation {
        pairs
            .iter()
            .map(|&(tag, value)| (Tag::new(tag), DesignCoord::new(value)))
            .collect()
    }

    #[test]
    fn derives_masters_from_mappings() {
        let mappings = [SpaceMapping {
            name: "Bold Filled".to_owned(),
            input: loc(&[(b"FILL", 100.0), (b"wght", 700.0)]),
            output: loc(&[(b"wght", 550.0)]),
        }];
        let masters = DesignSpace::new(&font(&[]), &default_axes(), &mappings)
            .unwrap()
            .masters;
        assert_eq!(masters.len(), 4);
        // Half way to the bold master (1), and all the way to the filled one (2).
        assert_eq!(masters[3].weights, [(1, 0.5), (2, 1.0), (0, -0.5)]);
        let location: Vec<f64> = masters[3]
            .location
            .iter()
            .map(|(_, at)| at.to_f64())
            .collect();
        assert_eq!(location, [100.0, 700.0]);
    }

    #[test]
    fn finds_the_master_at_the_axis_defaults() {
        assert_eq!(
            DesignSpace::new(&font(&[]), &default_axes(), &[])
                .unwrap()
                .default_master,
            0
        );
        let filled = to_ir_axes(&[
            axis("FILL", 0.0, 1.0, 1.0, &[[0.0, 0.0], [1.0, 100.0]]),
            axis("wght", 400.0, 400.0, 700.0, &[]),
        ])
        .unwrap();
        assert_eq!(
            DesignSpace::new(&font(&[]), &filled, &[])
                .unwrap()
                .default_master,
            2
        );
    }

    #[test]
    fn ignores_masters_that_are_not_on_an_axis_with_a_single_value() {
        let axes = to_ir_axes(&[
            axis("FILL", 0.0, 0.0, 0.0, &[]),
            axis("wght", 400.0, 400.0, 700.0, &[]),
        ])
        .unwrap();
        let mappings = [SpaceMapping {
            name: "Medium".to_owned(),
            input: loc(&[(b"wght", 500.0)]),
            output: loc(&[(b"wght", 550.0)]),
        }];
        let space = DesignSpace::new(&font(&[]), &axes, &mappings).unwrap();
        // Half way between the regular and the bold master, without the filled one (2).
        assert_eq!(space.masters[3].weights, [(1, 0.5), (0, 0.5)]);
    }

    #[test]
    fn rejects_masters_that_do_not_fit_on_the_axes() {
        let axes = |max| {
            to_ir_axes(&[
                axis("FILL", 0.0, 0.0, 1.0, &[[0.0, 0.0], [1.0, 100.0]]),
                axis("wght", 400.0, 400.0, max, &[]),
            ])
            .unwrap()
        };
        let mapping = |wght| {
            vec![SpaceMapping {
                name: "New".to_owned(),
                input: loc(&[(b"wght", wght)]),
                output: loc(&[(b"wght", 550.0)]),
            }]
        };
        for (axes, mappings, message) in [
            (
                axes(600.0),
                vec![],
                "master 'Bold' is outside the range of axis 'wght'",
            ),
            (
                axes(700.0),
                mapping(800.0),
                "mapping 'New' is outside the range of axis 'wght'",
            ),
            (
                axes(700.0),
                mapping(700.0),
                "mapping 'New' has the same location as another master",
            ),
        ] {
            let err = DesignSpace::new(&font(&[]), &axes, &mappings).unwrap_err();
            assert_eq!(err.to_string(), message);
        }
        let glyphs = source(&squares(&["home"])).replace("(100, 400); id", "(0, 700); id");
        let font = Font::load_from_string(&glyphs).unwrap();
        assert_eq!(
            DesignSpace::new(&font, &default_axes(), &[])
                .unwrap_err()
                .to_string(),
            "master 'Filled' has the same location as another master"
        );
        // The values of the source go down.
        let reversed = to_ir_axes(&[
            axis("FILL", 0.0, 1.0, 1.0, &[[0.0, 100.0], [1.0, 0.0]]),
            axis("wght", 400.0, 400.0, 700.0, &[]),
        ])
        .unwrap();
        DesignSpace::new(&crate::testing::font(&[]), &reversed, &[]).unwrap();
    }
}
