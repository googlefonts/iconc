//! In-memory axis pinning/removal and orphan-glyph detection for [`FontSpace`].

use crate::error::{Error, Result};
use crate::space::{FontSpace, axis_default_design_coord};
use crate::synth::LOCATION_EPSILON;
use font_types::Tag;
use fontdrasil::coords::DesignLocation;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

/// Collects glyph names that become unreachable orphans when `drop_axes` are removed from `space`.
/// Must be called BEFORE [`remove_axes_in_memory`].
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

/// Pure in-memory simultaneous axis removal on `space`, collapsing duplicate master and instance
/// locations by exact final surviving-axis coordinates to the dropped axes' combined default
/// (preferring exact matches over near matches within `1e-9`, treating omitted dropped-axis tags as
/// exact defaults, and breaking ties by first-seen index) and stripping rules referencing any
/// dropped axis.
///
/// Surviving entries are emitted in ascending order of each chosen entry's original index. Because
/// all axes in `axis_tags` are dropped in one pass, results are independent of `axis_tags` order
/// and intermediate collapsed groups are not required to contain a default master.
///
/// Returns an error without mutating `space` if `axis_tags` contains duplicates, if any tag is not
/// present in `space.axes`, if a dropped axis's default coordinate cannot be mapped to design
/// space, or if any final collapsed master group lacks a master sitting at every dropped axis's
/// default design coordinate.
pub(crate) fn remove_axes_in_memory(space: &mut FontSpace, axis_tags: &[Tag]) -> Result<()> {
    if axis_tags.is_empty() {
        return Ok(());
    }

    let mut dropped: Vec<(usize, Tag, f64)> = Vec::with_capacity(axis_tags.len());
    let mut dropped_set: HashSet<Tag> = HashSet::with_capacity(axis_tags.len());
    for &axis_tag in axis_tags {
        if !dropped_set.insert(axis_tag) {
            return Err(Error::InvalidConfig(format!(
                "Duplicate axis tag '{axis_tag}' in 'drop_axes'"
            )));
        }
        let (axis_idx, axis) = space
            .axes
            .iter()
            .enumerate()
            .find(|(_, axis)| Tag::from_str(&axis.tag).ok() == Some(axis_tag))
            .ok_or_else(|| {
                Error::InvalidConfig(format!(
                    "Cannot drop unknown axis '{axis_tag}': not present in font axes"
                ))
            })?;
        dropped.push((axis_idx, axis_tag, axis_default_design_coord(axis)?));
    }
    // Sort by `space.axes` order so diagnostics are independent of `axis_tags` order.
    dropped.sort_unstable_by_key(|&(axis_idx, _, _)| axis_idx);
    let dropped_defaults: Vec<(Tag, f64)> = dropped
        .into_iter()
        .map(|(_, tag, default_design)| (tag, default_design))
        .collect();

    let kept_sources =
        select_dropped_axis_indices(&space.sources, &dropped_defaults, &dropped_set, true, |s| {
            &s.location
        })?;
    let kept_instances = select_dropped_axis_indices(
        &space.instances,
        &dropped_defaults,
        &dropped_set,
        false,
        |i| &i.location,
    )?;

    space.axes.retain(|axis| {
        Tag::from_str(&axis.tag)
            .ok()
            .is_none_or(|t| !dropped_set.contains(&t))
    });
    space.rules.retain(|rule| {
        rule.conditions
            .iter()
            .all(|(tag, _, _)| !dropped_set.contains(tag))
    });
    space.sources = take_and_strip_axes(
        std::mem::take(&mut space.sources),
        kept_sources,
        &dropped_set,
        |s| &mut s.location,
    );
    space.instances = take_and_strip_axes(
        std::mem::take(&mut space.instances),
        kept_instances,
        &dropped_set,
        |i| &mut i.location,
    );
    Ok(())
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum DefaultMatch {
    None,
    Near,
    Exact,
}

fn default_match_rank(loc: &DesignLocation, dropped_defaults: &[(Tag, f64)]) -> DefaultMatch {
    let mut rank = DefaultMatch::Exact;
    for &(tag, default_design) in dropped_defaults {
        let Some(coord) = loc.get(tag) else {
            continue;
        };
        let val = coord.to_f64();
        if val != default_design {
            if (val - default_design).abs() <= LOCATION_EPSILON {
                rank = DefaultMatch::Near;
            } else {
                return DefaultMatch::None;
            }
        }
    }
    rank
}

/// Groups entries by exact final surviving-axis coordinates and returns each group's chosen index
/// sorted ascending by original index (preferring exact matches on dropped defaults over near
/// matches within [`LOCATION_EPSILON`], breaking ties by first-seen index).
fn select_dropped_axis_indices<T>(
    items: &[T],
    dropped_defaults: &[(Tag, f64)],
    dropped_set: &HashSet<Tag>,
    require_default: bool,
    loc_ref: impl Fn(&T) -> &DesignLocation,
) -> Result<Vec<usize>> {
    let mut seen: HashMap<DesignLocation, usize> = HashMap::with_capacity(items.len());
    let mut groups: Vec<(usize, DefaultMatch)> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let loc = loc_ref(item);
        let rank = default_match_rank(loc, dropped_defaults);
        let mut key = loc.clone();
        key.retain(|tag, _| !dropped_set.contains(tag));
        match seen.entry(key) {
            Entry::Vacant(slot) => {
                slot.insert(groups.len());
                groups.push((idx, rank));
            }
            Entry::Occupied(slot) if rank > groups[*slot.get()].1 => {
                groups[*slot.get()] = (idx, rank);
            }
            Entry::Occupied(_) => {}
        }
    }
    if require_default && groups.iter().any(|&(_, rank)| rank == DefaultMatch::None) {
        return Err(Error::InvalidConfig(format_missing_default_error(
            dropped_defaults,
        )));
    }
    let mut chosen: Vec<usize> = groups.into_iter().map(|(idx, _)| idx).collect();
    chosen.sort_unstable();
    Ok(chosen)
}

fn take_and_strip_axes<T>(
    items: Vec<T>,
    indices: Vec<usize>,
    dropped_set: &HashSet<Tag>,
    mut loc_mut: impl FnMut(&mut T) -> &mut DesignLocation,
) -> Vec<T> {
    let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
    indices
        .into_iter()
        .filter_map(|idx| slots[idx].take())
        .map(|mut item| {
            loc_mut(&mut item).retain(|tag, _| !dropped_set.contains(tag));
            item
        })
        .collect()
}

fn format_missing_default_error(dropped_defaults: &[(Tag, f64)]) -> String {
    if let &[(axis_tag, default_design)] = dropped_defaults {
        format!(
            "Cannot drop axis '{axis_tag}': no master sits at default design coordinate {default_design}"
        )
    } else {
        let desc: Vec<String> = dropped_defaults
            .iter()
            .map(|&(tag, default_design)| format!("{tag}={default_design}"))
            .collect();
        format!(
            "Cannot drop axes [{}]: no master sits at combined default design coordinates",
            desc.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::{AxisConfig, InstanceLocation, SourceLocation, SpaceRule};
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

        remove_axes_in_memory(&mut space, &[fill]).unwrap();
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

        assert!(remove_axes_in_memory(&mut space, &[grad]).is_err());
        assert_eq!(space.sources.len(), 2);

        remove_axes_in_memory(&mut space, &[fill]).unwrap();
        assert_eq!(space.sources.len(), 1);
        assert_eq!(space.sources[0].pool_idx, 1);
    }

    #[test]
    fn test_remove_axis_rejects_invalid_map_and_missing_default_master() {
        let fill = Tag::new(b"FILL");
        let wght = Tag::new(b"wght");

        let mut bad_map = base_space();
        bad_map.axes[1].map = vec![[100.0, 28.0], [700.0, 126.0]]; // missing default 400
        assert!(remove_axes_in_memory(&mut bad_map, &[wght]).is_err());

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
        assert!(remove_axes_in_memory(&mut no_default_master, &[fill]).is_err());

        // Named instances without a default-axis entry remain allowed (keep first in group).
        let mut instance_only = base_space();
        instance_only.instances = vec![InstanceLocation {
            name: "Bold Filled".into(),
            location: loc(&[(fill, 1.0), (wght, 700.0)]),
        }];
        remove_axes_in_memory(&mut instance_only, &[fill]).unwrap();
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

    fn three_axis_space() -> FontSpace {
        let mut space = base_space();
        space.axes[0].map = vec![[0.0, 0.0], [1.0, 100.0]];
        space.axes[1].map = vec![[100.0, 28.0], [400.0, 80.0], [700.0, 126.0]];
        space.axes.insert(
            1,
            AxisConfig {
                tag: "GRAD".into(),
                name: "Grade".into(),
                min: -50.0,
                default: 0.0,
                max: 50.0,
                map: Vec::new(),
                stat: Vec::new(),
            },
        );
        space
    }

    #[test]
    fn test_remove_axes_simultaneous_order_independent_and_corner_master() {
        let fill = Tag::new(b"FILL");
        let grad = Tag::new(b"GRAD");
        let wght = Tag::new(b"wght");

        // Order-independence: intermediate group `(GRAD=50, wght=126)` lacks `FILL=0`, yet the
        // final `wght=126` group contains `(FILL=0, GRAD=0)`.
        let mut staged = three_axis_space();
        staged.sources = vec![
            SourceLocation {
                pool_idx: 0,
                style_name: "Bold".into(),
                location: loc(&[(fill, 0.0), (grad, 0.0), (wght, 126.0)]),
            },
            SourceLocation {
                pool_idx: 1,
                style_name: "Bold Filled".into(),
                location: loc(&[(fill, 100.0), (grad, 0.0), (wght, 126.0)]),
            },
            SourceLocation {
                pool_idx: 2,
                style_name: "Bold Filled Graded".into(),
                location: loc(&[(fill, 100.0), (grad, 50.0), (wght, 126.0)]),
            },
        ];
        staged.instances = vec![
            InstanceLocation {
                name: "Filled".into(),
                location: loc(&[(fill, 100.0), (grad, 0.0), (wght, 80.0)]),
            },
            InstanceLocation {
                name: "Graded".into(),
                location: loc(&[(fill, 0.0), (grad, 50.0), (wght, 80.0)]),
            },
            InstanceLocation {
                name: "Corner".into(),
                location: loc(&[(fill, 100.0), (grad, 50.0), (wght, 126.0)]),
            },
            InstanceLocation {
                name: "Bold".into(),
                location: loc(&[(fill, 0.0), (grad, 0.0), (wght, 126.0)]),
            },
        ];

        let mut order_a = staged.clone();
        let mut order_b = staged;
        remove_axes_in_memory(&mut order_a, &[grad, fill]).unwrap();
        remove_axes_in_memory(&mut order_b, &[fill, grad]).unwrap();
        assert_eq!(order_a.axes.len(), 1);
        assert_eq!(order_b.axes.len(), 1);
        assert_eq!(order_a.sources.len(), 1);
        assert_eq!(order_a.sources[0].pool_idx, 0);
        assert_eq!(order_b.sources[0].pool_idx, 0);
        assert_eq!(order_a.sources[0].location, order_b.sources[0].location);
        let inst_a: Vec<_> = order_a.instances.iter().map(|i| i.name.as_str()).collect();
        let inst_b: Vec<_> = order_b.instances.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(inst_a, vec!["Filled", "Bold"]);
        assert_eq!(inst_a, inst_b);

        // Synthesized corner master `(100, 50, 126)` passes in both orders when all final `wght`
        // groups contain `(0, 0)`.
        let mut corner = three_axis_space();
        corner.sources = vec![
            SourceLocation {
                pool_idx: 0,
                style_name: "Regular".into(),
                location: loc(&[(fill, 0.0), (grad, 0.0), (wght, 80.0)]),
            },
            SourceLocation {
                pool_idx: 1,
                style_name: "Bold".into(),
                location: loc(&[(fill, 0.0), (grad, 0.0), (wght, 126.0)]),
            },
            SourceLocation {
                pool_idx: 2,
                style_name: "Corner".into(),
                location: loc(&[(fill, 100.0), (grad, 50.0), (wght, 126.0)]),
            },
        ];
        let mut corner_a = corner.clone();
        let mut corner_b = corner;
        remove_axes_in_memory(&mut corner_a, &[grad, fill]).unwrap();
        remove_axes_in_memory(&mut corner_b, &[fill, grad]).unwrap();
        let pools_a: Vec<_> = corner_a.sources.iter().map(|s| s.pool_idx).collect();
        let pools_b: Vec<_> = corner_b.sources.iter().map(|s| s.pool_idx).collect();
        assert_eq!(pools_a, vec![0, 1]);
        assert_eq!(pools_a, pools_b);

        // Missing combined default `(0, 0)` at `wght=126` fails with identical error and leaves
        // `space` untouched.
        let mut missing = three_axis_space();
        missing.sources = vec![
            SourceLocation {
                pool_idx: 0,
                style_name: "Regular".into(),
                location: loc(&[(fill, 0.0), (grad, 0.0), (wght, 80.0)]),
            },
            SourceLocation {
                pool_idx: 1,
                style_name: "Bold Filled".into(),
                location: loc(&[(fill, 100.0), (grad, 0.0), (wght, 126.0)]),
            },
            SourceLocation {
                pool_idx: 2,
                style_name: "Bold Graded".into(),
                location: loc(&[(fill, 0.0), (grad, 50.0), (wght, 126.0)]),
            },
        ];
        let mut missing_a = missing.clone();
        let mut missing_b = missing;
        let err_a = remove_axes_in_memory(&mut missing_a, &[grad, fill])
            .expect_err("missing combined default must fail");
        let err_b = remove_axes_in_memory(&mut missing_b, &[fill, grad])
            .expect_err("missing combined default must fail");
        assert_eq!(err_a.to_string(), err_b.to_string());
        assert_eq!(missing_a.axes.len(), 3);
        assert_eq!(missing_a.sources.len(), 3);

        // Duplicate axis tag is rejected cleanly without mutating `space`.
        let dup_err = remove_axes_in_memory(&mut missing_a, &[fill, fill])
            .expect_err("duplicate drop axis must fail");
        assert!(dup_err.to_string().contains("Duplicate axis tag"));
        assert_eq!(missing_a.axes.len(), 3);
    }

    #[test]
    fn test_remove_axes_prefers_exact_over_near_default() {
        let fill = Tag::new(b"FILL");
        let wght = Tag::new(b"wght");
        let make_src = |pool_idx, name: &str, f, w| SourceLocation {
            pool_idx,
            style_name: name.into(),
            location: loc(&[(fill, f), (wght, w)]),
        };

        // Exact default (`Regular`) beats earlier near default (`Almost`), and emitted order
        // follows ascending original index.
        let mut space = base_space();
        space.sources = vec![
            make_src(0, "Almost", 5e-10, 400.0),
            make_src(1, "Bold", 0.0, 700.0),
            make_src(2, "Regular", 0.0, 400.0),
            make_src(3, "AlmostBold", 2e-10, 700.0),
        ];
        remove_axes_in_memory(&mut space, &[fill]).unwrap();
        let pools: Vec<_> = space.sources.iter().map(|s| s.pool_idx).collect();
        assert_eq!(pools, vec![1, 2]);
    }
}
