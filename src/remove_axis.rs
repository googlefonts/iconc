//! In-memory axis pinning/removal and orphan-glyph detection for [`FontSpace`].

use crate::error::{Error, Result};
use crate::space::{AxisConfig, FontSpace, axis_default_design_coord};
use font_types::Tag;
use fontdrasil::coords::DesignLocation;
use std::collections::HashSet;
use std::str::FromStr;

const DEFAULT_COORD_EPSILON: f64 = 1e-9;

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
/// locations by transitive single-linkage grouping on their final surviving axes (within `1e-9`
/// tolerance per axis) to the dropped axes' combined default (preferring exact matches over near
/// matches, breaking ties by first-seen index) and stripping rules referencing any dropped axis.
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
            .find(|(_, axis)| axis_matches_tag(axis, axis_tag))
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

fn axis_matches_tag(axis: &AxisConfig, axis_tag: Tag) -> bool {
    Tag::from_str(&axis.tag).ok() == Some(axis_tag)
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum DefaultMatch {
    None,
    Near,
    Exact,
}

fn classify_default_match(loc: &DesignLocation, dropped_defaults: &[(Tag, f64)]) -> DefaultMatch {
    let mut all_exact = true;
    for &(tag, default_design) in dropped_defaults {
        let Some(coord) = loc.get(tag) else {
            continue;
        };
        let val = coord.to_f64();
        if val != default_design {
            if (val - default_design).abs() > DEFAULT_COORD_EPSILON {
                return DefaultMatch::None;
            }
            all_exact = false;
        }
    }
    if all_exact {
        DefaultMatch::Exact
    } else {
        DefaultMatch::Near
    }
}

fn find_root(parent: &mut [usize], mut idx: usize) -> usize {
    while parent[idx] != idx {
        parent[idx] = parent[parent[idx]];
        idx = parent[idx];
    }
    idx
}

fn union_roots(parent: &mut [usize], a: usize, b: usize) {
    let ra = find_root(parent, a);
    let rb = find_root(parent, b);
    match ra.cmp(&rb) {
        std::cmp::Ordering::Less => parent[rb] = ra,
        std::cmp::Ordering::Greater => parent[ra] = rb,
        std::cmp::Ordering::Equal => {}
    }
}

/// Groups entries by transitive single-linkage connectivity on their final surviving axes (within
/// `DEFAULT_COORD_EPSILON` per axis) and returns each group's chosen index sorted ascending by
/// original index. Within each group, prefers exact matches (`==`) on every dropped axis's default
/// design coordinate over near matches (`<= DEFAULT_COORD_EPSILON`), breaking ties by first-seen
/// index. When `require_default` is `true`, returns an error if any final group lacks a default
/// entry.
fn select_dropped_axis_indices<T>(
    items: &[T],
    dropped_defaults: &[(Tag, f64)],
    dropped_set: &HashSet<Tag>,
    require_default: bool,
    loc_ref: impl Fn(&T) -> &DesignLocation,
) -> Result<Vec<usize>> {
    let n = items.len();
    let mut surviving: Vec<DesignLocation> = Vec::with_capacity(n);
    let mut matches: Vec<DefaultMatch> = Vec::with_capacity(n);
    for item in items {
        let loc = loc_ref(item);
        matches.push(classify_default_match(loc, dropped_defaults));
        let mut s = loc.clone();
        s.retain(|tag, _| !dropped_set.contains(tag));
        surviving.push(s);
    }

    let mut parent: Vec<usize> = (0..n).collect();
    for i in 0..n {
        for j in (i + 1)..n {
            if locations_approx_equal(&surviving[i], &surviving[j]) {
                union_roots(&mut parent, i, j);
            }
        }
    }

    let mut best_by_root: Vec<Option<(usize, DefaultMatch)>> = vec![None; n];
    for (idx, &rank) in matches.iter().enumerate() {
        let root = find_root(&mut parent, idx);
        match best_by_root[root] {
            Some((_, best_rank)) if rank <= best_rank => {}
            _ => best_by_root[root] = Some((idx, rank)),
        }
    }

    let mut chosen: Vec<usize> = Vec::new();
    for (idx, rank) in best_by_root.into_iter().flatten() {
        if require_default && rank == DefaultMatch::None {
            return Err(Error::InvalidConfig(format_missing_default_error(
                dropped_defaults,
            )));
        }
        chosen.push(idx);
    }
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

fn locations_approx_equal(a: &DesignLocation, b: &DesignLocation) -> bool {
    let mut a_iter = a.iter();
    let mut b_iter = b.iter();
    loop {
        match (a_iter.next(), b_iter.next()) {
            (Some((at, av)), Some((bt, bv))) => {
                if at != bt || (av.to_f64() - bv.to_f64()).abs() > DEFAULT_COORD_EPSILON {
                    return false;
                }
            }
            (None, None) => return true,
            _ => return false,
        }
    }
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
    fn test_remove_axes_groups_surviving_coords_with_epsilon() {
        let fill = Tag::new(b"FILL");
        let wght = Tag::new(b"wght");

        let mut within = base_space();
        within.sources = vec![
            SourceLocation {
                pool_idx: 0,
                style_name: "Regular Filled".into(),
                location: loc(&[(fill, 1.0), (wght, 400.0 + 1e-10)]),
            },
            SourceLocation {
                pool_idx: 1,
                style_name: "Regular".into(),
                location: loc(&[(fill, 5e-10), (wght, 400.0)]),
            },
        ];
        remove_axes_in_memory(&mut within, &[fill]).unwrap();
        assert_eq!(within.sources.len(), 1);
        assert_eq!(within.sources[0].pool_idx, 1);

        let mut outside = base_space();
        outside.sources = vec![
            SourceLocation {
                pool_idx: 0,
                style_name: "Regular".into(),
                location: loc(&[(fill, 0.0), (wght, 400.0)]),
            },
            SourceLocation {
                pool_idx: 1,
                style_name: "Regular Filled".into(),
                location: loc(&[(fill, 1.0), (wght, 400.0 + 1e-8)]),
            },
        ];
        assert!(remove_axes_in_memory(&mut outside, &[fill]).is_err());
    }

    #[test]
    fn test_remove_axes_transitive_grouping_and_exact_over_near_default() {
        let fill = Tag::new(b"FILL");
        let wght = Tag::new(b"wght");

        let make_src = |pool_idx, name: &str, f, w| SourceLocation {
            pool_idx,
            style_name: name.into(),
            location: loc(&[(fill, f), (wght, w)]),
        };
        let a = || make_src(0, "A", 1.0, 400.0);
        let b = || make_src(1, "B", 0.0, 400.0 + 0.8e-9);
        let c = || make_src(2, "C", 1.0, 400.0 + 1.6e-9);

        // `A` and `C` are `1.6e-9` apart, bridged transitively by `B` (`0.8e-9` from each).
        for perm in [
            vec![a(), b(), c()],
            vec![b(), c(), a()],
            vec![c(), a(), b()],
        ] {
            let mut space = base_space();
            space.sources = perm;
            remove_axes_in_memory(&mut space, &[fill]).expect("transitive chain must merge");
            assert_eq!(space.sources.len(), 1);
            assert_eq!(space.sources[0].pool_idx, 1);
        }

        // Exact default (`Regular`) beats earlier near default (`Almost`), and ties among equal
        // ranks keep the first-seen entry; emitted order follows chosen original index.
        let mut exact_vs_near = base_space();
        exact_vs_near.sources = vec![
            make_src(0, "Almost", 5e-10, 400.0),
            make_src(1, "Bold", 0.0, 700.0),
            make_src(2, "Regular", 0.0, 400.0),
            make_src(3, "AlmostBold", 2e-10, 700.0),
        ];
        remove_axes_in_memory(&mut exact_vs_near, &[fill]).unwrap();
        let pools: Vec<_> = exact_vs_near.sources.iter().map(|s| s.pool_idx).collect();
        assert_eq!(pools, vec![1, 2]);
    }
}
