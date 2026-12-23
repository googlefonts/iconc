//! In-memory axis pinning/removal and orphan-glyph detection for [`FontSpace`].

use crate::error::{Error, Result};
use crate::space::{AxisConfig, FontSpace, axis_default_design_coord};
use fontdrasil::coords::DesignLocation;
use fontdrasil::types::Tag;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

const DEFAULT_COORD_EPSILON: f64 = 1e-9;

/// Collects glyph names that become unreachable orphans when `drop_axes` are removed from `space`.
/// Must be called BEFORE [`remove_axis_in_memory`].
pub(crate) fn collect_dropped_axis_orphans(
    space: &FontSpace,
    drop_axes: &[Tag],
    encoded_glyphs: &HashSet<&str>,
) -> HashSet<String> {
    let (dropped_rules, surviving_rules): (Vec<_>, Vec<_>) = space.rules.iter().partition(|rule| {
        rule.conditions
            .iter()
            .any(|(tag, _, _)| drop_axes.contains(tag))
    });

    let surviving_glyphs: HashSet<&str> = surviving_rules
        .into_iter()
        .flat_map(|rule| rule.substitutions.iter())
        .flat_map(|(from, with)| [from.as_str(), with.as_str()])
        .collect();

    dropped_rules
        .into_iter()
        .flat_map(|rule| rule.substitutions.iter())
        .map(|(_, with)| with.as_str())
        .filter(|g| !surviving_glyphs.contains(g) && !encoded_glyphs.contains(g))
        .map(str::to_owned)
        .collect()
}

/// Pure in-memory axis removal on `space`, collapsing duplicate master and instance locations to
/// the dropped axis's default and stripping rules referencing it.
///
/// Returns an error if `axis_tag` is not present in `space.axes`, if its default coordinate cannot
/// be mapped to design space, or if any collapsed master group has no master sitting at the
/// dropped axis's default design coordinate.
pub(crate) fn remove_axis_in_memory(space: &mut FontSpace, axis_tag: Tag) -> Result<()> {
    let axis = space
        .axes
        .iter()
        .find(|axis| axis_matches_tag(axis, axis_tag))
        .ok_or_else(|| {
            Error::InvalidConfig(format!(
                "Cannot drop unknown axis '{axis_tag}': not present in font axes"
            ))
        })?;
    let removed_default_design = axis_default_design_coord(axis)?;

    space.axes.retain(|axis| !axis_matches_tag(axis, axis_tag));
    space
        .rules
        .retain(|rule| rule.conditions.iter().all(|&(tag, _, _)| tag != axis_tag));

    let is_default = |val: f64| (val - removed_default_design).abs() <= DEFAULT_COORD_EPSILON;

    space.sources = dedup_dropped_axis(
        std::mem::take(&mut space.sources),
        axis_tag,
        is_default,
        true,
        |s| &mut s.location,
        removed_default_design,
    )?;
    space.instances = dedup_dropped_axis(
        std::mem::take(&mut space.instances),
        axis_tag,
        is_default,
        false,
        |i| &mut i.location,
        removed_default_design,
    )?;
    Ok(())
}

fn axis_matches_tag(axis: &AxisConfig, axis_tag: Tag) -> bool {
    Tag::from_str(&axis.tag).ok() == Some(axis_tag)
}

/// Removes `axis_tag` from each entry's location and collapses colliding locations, preferring
/// entries sitting at the dropped axis's default coordinate. When `require_default` is `true`,
/// returns an error if any collapsed group lacks an entry at `default_design`.
fn dedup_dropped_axis<T>(
    items: Vec<T>,
    axis_tag: Tag,
    is_default: impl Fn(f64) -> bool,
    require_default: bool,
    mut loc_mut: impl FnMut(&mut T) -> &mut DesignLocation,
    default_design: f64,
) -> Result<Vec<T>> {
    let mut seen: HashMap<DesignLocation, usize> = HashMap::with_capacity(items.len());
    let mut out: Vec<T> = Vec::with_capacity(items.len());
    let mut has_default: Vec<bool> = Vec::with_capacity(items.len());
    for mut item in items {
        let loc = loc_mut(&mut item);
        let at_default = loc.get(axis_tag).is_none_or(|c| is_default(c.to_f64()));
        loc.remove(axis_tag);
        match seen.entry(loc.clone()) {
            Entry::Occupied(occupied) => {
                let idx = *occupied.get();
                if !has_default[idx] && at_default {
                    out[idx] = item;
                    has_default[idx] = true;
                }
            }
            Entry::Vacant(vacant) => {
                vacant.insert(out.len());
                out.push(item);
                has_default.push(at_default);
            }
        }
    }
    if require_default && has_default.iter().any(|&ok| !ok) {
        return Err(Error::InvalidConfig(format!(
            "Cannot drop axis '{axis_tag}': no master sits at default design coordinate {default_design}"
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::{InstanceLocation, SourceLocation, SpaceRule};
    use fontdrasil::coords::DesignCoord;
    use fontdrasil::types::GlyphName;

    fn loc(pairs: &[(Tag, f64)]) -> DesignLocation {
        pairs
            .iter()
            .map(|&(t, v)| (t, DesignCoord::new(v)))
            .collect()
    }

    fn base_space() -> FontSpace {
        FontSpace {
            axes: vec![
                AxisConfig {
                    tag: "FILL".into(),
                    name: "Fill".into(),
                    min: 0.0,
                    default: 0.0,
                    max: 1.0,
                    map: Vec::new(),
                    stat: Vec::new(),
                },
                AxisConfig {
                    tag: "wght".into(),
                    name: "Weight".into(),
                    min: 100.0,
                    default: 400.0,
                    max: 700.0,
                    map: Vec::new(),
                    stat: Vec::new(),
                },
            ],
            ..FontSpace::default()
        }
    }

    #[test]
    fn test_remove_axis_deduplicates_instances_preferring_default() {
        let fill = Tag::new(b"FILL");
        let wght = Tag::new(b"wght");
        let mut space = base_space();
        space.instances = vec![
            InstanceLocation {
                name: "Regular Filled".into(),
                location: loc(&[(fill, 1.0), (wght, 400.0)]),
            },
            InstanceLocation {
                name: "Regular".into(),
                location: loc(&[(fill, -0.0), (wght, 400.0)]),
            },
            InstanceLocation {
                name: "Bold".into(),
                location: loc(&[(fill, 0.0), (wght, 700.0)]),
            },
            InstanceLocation {
                name: "Zero Pos".into(),
                location: loc(&[(fill, 0.0), (wght, 0.0)]),
            },
            InstanceLocation {
                name: "Zero Neg Dup".into(),
                location: loc(&[(fill, 1.0), (wght, -0.0)]),
            },
        ];

        remove_axis_in_memory(&mut space, fill).unwrap();
        let names: Vec<_> = space.instances.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["Regular", "Bold", "Zero Pos"]);
    }

    #[test]
    fn test_remove_axis_deduplicates_sources_and_rejects_unknown_axis() {
        let fill = Tag::new(b"FILL");
        let wght = Tag::new(b"wght");
        let grad = Tag::new(b"GRAD");
        let mut space = base_space();
        space.sources = vec![
            SourceLocation {
                pool_idx: 0,
                style_name: "Regular Filled".into(),
                location: loc(&[(fill, 1.0), (wght, 400.0)]),
            },
            SourceLocation {
                pool_idx: 1,
                style_name: "Regular".into(),
                location: loc(&[(fill, 0.0), (wght, 400.0)]),
            },
        ];

        assert!(remove_axis_in_memory(&mut space, grad).is_err());
        assert_eq!(space.sources.len(), 2);

        remove_axis_in_memory(&mut space, fill).unwrap();
        assert_eq!(space.sources.len(), 1);
        assert_eq!(space.sources[0].pool_idx, 1);
    }

    #[test]
    fn test_remove_axis_rejects_invalid_map_and_missing_default_master() {
        let fill = Tag::new(b"FILL");
        let wght = Tag::new(b"wght");

        let mut bad_map = base_space();
        bad_map.axes[1].map = vec![[100.0, 28.0], [700.0, 126.0]]; // missing default 400
        assert!(remove_axis_in_memory(&mut bad_map, wght).is_err());

        let mut no_default_master = base_space();
        no_default_master.sources = vec![
            SourceLocation {
                pool_idx: 0,
                style_name: "Regular".into(),
                location: loc(&[(fill, 0.0), (wght, 400.0)]),
            },
            SourceLocation {
                pool_idx: 1,
                style_name: "Bold Filled".into(),
                location: loc(&[(fill, 1.0), (wght, 700.0)]),
            },
        ];
        assert!(remove_axis_in_memory(&mut no_default_master, fill).is_err());

        // Named instances without a default-axis entry remain allowed (keep first in group).
        let mut instance_only = base_space();
        instance_only.instances = vec![InstanceLocation {
            name: "Bold Filled".into(),
            location: loc(&[(fill, 1.0), (wght, 700.0)]),
        }];
        remove_axis_in_memory(&mut instance_only, fill).unwrap();
        assert_eq!(instance_only.instances.len(), 1);
        assert_eq!(instance_only.instances[0].name, "Bold Filled");
    }

    #[test]
    fn test_collect_dropped_axis_orphans() {
        let fill = Tag::new(b"FILL");
        let mut space = base_space();
        space.rules = vec![SpaceRule {
            conditions: vec![(fill, Some(0.5), Some(1.0))],
            substitutions: vec![(GlyphName::from("home"), GlyphName::from("home.fill"))],
        }];

        let encoded = HashSet::from(["home"]);
        let orphans = collect_dropped_axis_orphans(&space, &[fill], &encoded);
        assert_eq!(orphans, HashSet::from(["home.fill".to_owned()]));
    }
}
