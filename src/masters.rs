//! The design space: its axes, and the masters drawn or derived on them.

use crate::manifest::{AxisConfig, Manifest};
use crate::{Error, Result};
use fontdrasil::coords::{DesignCoord, DesignLocation, NormalizedLocation, UserCoord};
use fontdrasil::types::{Axes, Axis, Tag};
use fontdrasil::variations::{RoundingBehaviour, VariationModel};
use glyphs_reader::Font;
use indexmap::IndexMap;
use std::collections::{HashMap, HashSet};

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
    pub(crate) fn new(font: &Font, manifest: &Manifest) -> Result<Self> {
        let axes = read_axes(font, &manifest.axes)?;
        let default = axes
            .iter()
            .map(|axis| (axis.tag, default_of(axis)))
            .collect();
        let drawn: Vec<_> = (font.masters.iter())
            .map(|master| design_location(&axes, &master.axes_values))
            .collect();
        let default_master = (drawn.iter().position(|location| *location == default))
            .ok_or_else(|| Error::InvalidSource("no master at the axis defaults".to_owned()))?;
        let (mapped, sampled): (Vec<_>, Vec<_>) = (manifest.mappings.values())
            .map(|mapping| {
                let input = locate(&axes, &mapping.input, &default);
                let output = locate(&axes, &mapping.output, &input);
                (input, output)
            })
            .unzip();

        let masters = (font.masters.iter()).map(|master| format!("master '{}'", master.name));
        let mappings = (manifest.mappings.keys()).map(|name| format!("mapping '{name}'"));
        let mut seen = HashSet::new();
        for (name, location) in masters.chain(mappings).zip(drawn.iter().chain(&mapped)) {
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

        let weights = interpolation_weights(&axes, &drawn, &sampled)?;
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
            axes,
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
fn locate(axes: &Axes, coords: &IndexMap<Tag, f64>, rest: &DesignLocation) -> DesignLocation {
    (axes.iter())
        .filter_map(|axis| {
            let coord = coords.get(&axis.tag).copied().map(DesignCoord::new);
            Some((axis.tag, coord.or(rest.get(axis.tag))?))
        })
        .collect()
}

/// Gives the axes of the source the ranges of the manifest.
fn read_axes(font: &Font, configs: &IndexMap<Tag, AxisConfig>) -> Result<Axes> {
    let axes: Option<Vec<_>> = (font.axes.iter())
        .map(|axis| Some((axis, configs.get_key_value(&axis.tag.parse::<Tag>().ok()?)?)))
        .collect();
    let axes = axes
        .filter(|axes| axes.len() == configs.len())
        .ok_or_else(|| {
            let tags: Vec<&str> = font.axes.iter().map(|axis| axis.tag.as_str()).collect();
            Error::InvalidConfig(format!("'axes' must have the axes of the source: {tags:?}"))
        })?;
    (axes.into_iter())
        .map(|(axis, (&tag, config))| read_axis(&axis.name, tag, config))
        .collect()
}

fn read_axis(name: &str, tag: Tag, config: &AxisConfig) -> Result<Axis> {
    let [min, default, max] = [config.min, config.default, config.max].map(UserCoord::new);
    let converter = config.converter(tag)?;
    Ok(Axis {
        name: name.to_owned(),
        tag,
        min,
        default,
        max,
        hidden: config.hidden,
        converter,
        localized_names: HashMap::new(),
    })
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
    use crate::testing::{font, manifest, source, squares};
    use serde_json::{Value, json};

    fn space(changes: Value) -> Result<DesignSpace> {
        DesignSpace::new(&font(&[]), &manifest(changes))
    }

    #[test]
    fn derives_masters_from_mappings() {
        let space = space(json!({ "mappings": {
            "Bold Filled": { "in": { "FILL": 100, "wght": 700 }, "out": { "wght": 550 } },
        } }));
        let masters = space.unwrap().masters;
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
        assert_eq!(space(json!({})).unwrap().default_master, 0);
        let filled = space(json!({ "axes": {
            "FILL": { "min": 0, "default": 1, "max": 1, "map": [[0, 0], [1, 100]] },
            "wght": { "min": 400, "default": 400, "max": 700 },
        } }));
        assert_eq!(filled.unwrap().default_master, 2);
    }

    #[test]
    fn reads_hidden_axis_flag() {
        let default = space(json!({})).unwrap();
        assert!(!default.axes.get(&Tag::new(b"FILL")).unwrap().hidden);
        let hidden = space(json!({ "axes": {
            "FILL": { "min": 0, "default": 0, "max": 1, "hidden": true, "map": [[0, 0], [1, 100]] },
            "wght": { "min": 400, "default": 400, "max": 700 },
        } }))
        .unwrap();
        assert!(hidden.axes.get(&Tag::new(b"FILL")).unwrap().hidden);
        assert!(!hidden.axes.get(&Tag::new(b"wght")).unwrap().hidden);
    }

    #[test]
    fn ignores_masters_that_are_not_on_an_axis_with_a_single_value() {
        let space = space(json!({
            "axes": {
                "FILL": { "min": 0, "default": 0, "max": 0 },
                "wght": { "min": 400, "default": 400, "max": 700 },
            },
            "mappings": { "Medium": { "in": { "wght": 500 }, "out": { "wght": 550 } } },
        }));
        // Half way between the regular and the bold master, without the filled one (2).
        assert_eq!(space.unwrap().masters[3].weights, [(1, 0.5), (0, 0.5)]);
    }

    #[test]
    fn rejects_masters_that_do_not_fit_on_the_axes() {
        let fill = json!({ "min": 0, "default": 0, "max": 1, "map": [[0, 0], [1, 100]] });
        let axes =
            |max| json!({ "FILL": fill, "wght": { "min": 400, "default": 400, "max": max } });
        let mapping = |wght| json!({ "New": { "in": { "wght": wght }, "out": { "wght": 550 } } });
        for (changes, message) in [
            (
                json!({ "axes": axes(600) }),
                "master 'Bold' is outside the range of axis 'wght'",
            ),
            (
                json!({ "axes": axes(700), "mappings": mapping(800) }),
                "mapping 'New' is outside the range of axis 'wght'",
            ),
            (
                json!({ "axes": axes(700), "mappings": mapping(700) }),
                "mapping 'New' has the same location as another master",
            ),
        ] {
            assert_eq!(space(changes).unwrap_err().to_string(), message);
        }
        let glyphs = source(&squares(&["home"])).replace("(100, 400); id", "(0, 700); id");
        let font = Font::load_from_string(&glyphs).unwrap();
        assert_eq!(
            (DesignSpace::new(&font, &manifest(json!({}))).unwrap_err()).to_string(),
            "master 'Filled' has the same location as another master"
        );
        // The values of the source go down.
        space(json!({ "axes": {
            "FILL": { "min": 0, "default": 1, "max": 1, "map": [[0, 100], [1, 0]] },
            "wght": { "min": 400, "default": 400, "max": 700 },
        } }))
        .unwrap();
    }

    #[test]
    fn rejects_axes_that_do_not_fit_the_source() {
        let wght = json!({ "min": 400, "default": 400, "max": 700 });
        for (fill, message) in [
            (
                json!({ "min": 0, "default": 2, "max": 1 }),
                "axis 'FILL': expected min <= default",
            ),
            (
                json!({ "min": 0, "default": 0, "max": 1, "map": [[0, 0], [0.5, 100]] }),
                "axis 'FILL': 'map' must have min, default and max",
            ),
            (
                json!({ "min": 0, "default": 50, "max": 100 }),
                "no master at the axis defaults",
            ),
        ] {
            let error = space(json!({ "axes": { "FILL": fill, "wght": wght } })).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
        let error = space(json!({ "axes": { "wght": wght } })).unwrap_err();
        assert_eq!(
            error.to_string(),
            "'axes' must have the axes of the source: [\"FILL\", \"wght\"]"
        );
    }
}
