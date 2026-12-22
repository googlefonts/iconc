//! What one target takes from the source: glyphs, ligatures, and substitution rules.

use crate::codepoints::CodepointMap;
use crate::manifest::{Conditions, GlyphFilter, Manifest, Target};
use fontdrasil::coords::DesignCoord;
use fontdrasil::types::{Axes, GlyphName, Tag};
use fontir::ir::{Condition, Rule, Substitution, VariableFeature};
use glyphs_reader::Font;
use indexmap::IndexMap;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

/// The glyphs of a target by name, in source order.
pub(crate) type TargetGlyphs = IndexMap<GlyphName, TargetGlyph>;

#[derive(Debug)]
pub(crate) struct TargetGlyph {
    /// Index of the drawing in the glyph order of the source.
    pub source: usize,
    pub codepoints: Vec<u32>,
}

impl TargetGlyph {
    /// Whether this is a character to type icon names with, rather than an icon.
    fn is_text(&self) -> bool {
        is_text(&self.codepoints)
    }
}

fn is_text(codepoints: &[u32]) -> bool {
    codepoints.iter().any(|&codepoint| codepoint < 0x100)
}

/// Splits a glyph name into its icon and variant, which is empty for the icon itself.
fn split_variant(name: &str) -> (&str, &str) {
    (name.split_once('.').filter(|(icon, _)| !icon.is_empty())).unwrap_or((name, ""))
}

/// What `variant` adds to `base`: `fill` for `round-fill` and `round`.
fn extension<'a>(variant: &'a str, base: &str) -> Option<&'a str> {
    let rest = variant.strip_prefix(base)?;
    if rest.is_empty() {
        Some(rest)
    } else {
        rest.strip_prefix('-')
    }
}

/// The name people type for an icon. Glyph names cannot start with a digit, so `10k` is `_10k`.
fn typed_name(glyph: &str) -> &str {
    (glyph.strip_prefix('_'))
        .filter(|name| name.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(glyph)
}

impl GlyphFilter {
    /// Whether this leaves out `variant` of an `icon` that has `all_variants`.
    fn excludes(&self, icon: &str, variant: &str, all_variants: &[&str]) -> bool {
        let has = |variants: &[&str], base: &String| {
            (variants.iter()).any(|variant| extension(variant, base).is_some())
        };
        self.exclude_glyphs.contains(icon)
            || (self.exclude_variants.iter()).any(|excluded| has(&[variant], excluded))
            || (self.superseded_variants.iter())
                .any(|(worse, better)| has(&[variant], worse) && has(all_variants, better))
    }
}

/// The filters of `target`, its own before the shared one.
fn filters<'a>(manifest: &'a Manifest, target: &'a Target) -> Vec<&'a GlyphFilter> {
    let preset = target.preset.as_ref().map(|name| &manifest.presets[name]);
    std::iter::once(&target.glyphs).chain(preset).collect()
}

/// The aliases that `target` does not leave out, with their icons.
fn aliases<'a>(
    manifest: &'a Manifest,
    target: &'a Target,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    let filters = filters(manifest, target);
    (manifest.aliases.iter())
        .filter(move |(alias, _)| !filters.iter().any(|f| f.exclude_glyphs.contains(*alias)))
        .map(|(alias, icon)| (alias.as_str(), icon.as_str()))
}

/// Picks and names the glyphs of a target, and assigns their codepoints.
pub(crate) fn select_glyphs(
    font: &Font,
    manifest: &Manifest,
    target: &Target,
    codepoints: &CodepointMap,
) -> TargetGlyphs {
    let listed = |name: &str| {
        let listed = codepoints
            .get(name)
            .or_else(|| codepoints.get(typed_name(name)))?;
        Some(listed.iter().map(|&codepoint| u32::from(codepoint)))
    };
    let drawn = |name: &str| Some(&font.glyphs.get(name)?.unicode).filter(|u| !u.is_empty());
    let mut glyphs: TargetGlyphs = (pick_drawings(font, &filters(manifest, target)).into_iter())
        .map(|(source, name)| {
            let own = drawn(&name).or_else(|| drawn(&font.glyph_order[source]));
            let own = own.cloned().unwrap_or_default();
            let codepoints = match listed(&name) {
                Some(listed) if !is_text(&own) => listed.collect(),
                _ => own,
            };
            (GlyphName::from(name), TargetGlyph { source, codepoints })
        })
        .collect();
    for (alias, icon) in aliases(manifest, target) {
        if !glyphs.contains_key(alias)
            && let (Some(glyph), Some(listed)) = (glyphs.get_mut(icon), listed(alias))
        {
            glyph.codepoints.extend(listed);
        }
    }
    glyphs
}

/// Applies `filters`. Returns the index of every drawing that is left, and its name in the font.
fn pick_drawings(font: &Font, filters: &[&GlyphFilter]) -> Vec<(usize, String)> {
    let mut variants: HashMap<&str, Vec<&str>> = HashMap::new();
    for (icon, variant) in font.glyph_order.iter().map(|name| split_variant(name)) {
        variants.entry(icon).or_default().push(variant);
    }
    let promoted: Vec<&String> = filters.iter().flat_map(|f| &f.promote_variants).collect();

    // Of the drawings that get the same name, take the one that is promoted first. The one that
    // has the name to begin with comes last.
    let mut picked: HashMap<String, (usize, usize)> = HashMap::new();
    for (source, name) in font.glyph_order.iter().enumerate() {
        let (icon, variant) = split_variant(name);
        if filters
            .iter()
            .any(|f| f.excludes(icon, variant, &variants[icon]))
        {
            continue;
        }
        let promotion = (promoted.iter().enumerate())
            .find_map(|(rank, base)| Some((rank, extension(variant, base)?)));
        let (rank, variant) = promotion.unwrap_or((promoted.len(), variant));
        let name = if variant.is_empty() {
            icon.to_owned()
        } else {
            format!("{icon}.{variant}")
        };
        let rank = (rank, source);
        (picked.entry(name))
            .and_modify(|best| *best = rank.min(*best))
            .or_insert(rank);
    }
    let picked = picked.into_iter().map(|(name, (_, source))| (source, name));
    let mut picked: Vec<_> = picked.collect();
    picked.sort_unstable();
    picked
}

/// Writes the feature code that turns the typed name of an icon, or of an alias, into the icon.
pub(crate) fn ligatures(manifest: &Manifest, target: &Target, glyphs: &TargetGlyphs) -> String {
    let characters: HashMap<u32, &str> = (glyphs.iter())
        .flat_map(|(name, glyph)| glyph.codepoints.iter().map(move |&c| (c, name.as_str())))
        .collect();
    let icons = (glyphs.iter())
        .filter(|(name, glyph)| !name.as_str().contains('.') && !glyph.is_text())
        .map(|(name, _)| (typed_name(name.as_str()), name.as_str()));
    let aliases = aliases(manifest, target).filter(|(alias, icon)| {
        glyphs.contains_key(*icon) && !manifest.codepoint_only_aliases.iter().any(|a| a == alias)
    });

    // An icon keeps its name when an alias claims it too.
    let mut ligatures: BTreeMap<String, &str> = BTreeMap::new();
    for (name, glyph) in icons.chain(aliases) {
        // Characters without a glyph cannot be typed.
        let input = name.chars().map(|c| characters.get(&u32::from(c)).copied());
        let input: Option<Vec<&str>> = input.collect();
        if let Some(input) = input.filter(|input| input.len() > 1) {
            ligatures.entry(input.join(" ")).or_insert(glyph);
        }
    }
    let mut code = String::from("languagesystem DFLT dflt;\nlanguagesystem latn dflt;\n");
    code.push_str("feature rlig {\n");
    for (input, glyph) in ligatures {
        let _ = writeln!(code, "  sub {input} by \\{glyph};");
    }
    code.push_str("} rlig;\n");
    code
}

/// Builds the substitutions that the rules make on `axes`.
pub(crate) fn variations(
    manifest: &Manifest,
    axes: &Axes,
    glyphs: &TargetGlyphs,
) -> Option<VariableFeature> {
    // Rules go with the axes that they depend on.
    let applies = |conditions: &Conditions| conditions.keys().all(|tag| axes.contains(tag));
    let manual: Vec<(&Conditions, Vec<_>)> = (manifest.rules.manual.values())
        .filter(|rule| applies(&rule.conditions))
        .map(|rule| {
            let subs = (rule.sub.iter())
                .map(|(from, to)| (from.as_str(), to.as_str()))
                .filter(|(from, to)| glyphs.contains_key(*from) && glyphs.contains_key(*to));
            (&rule.conditions, subs.collect())
        })
        .collect();
    let manual_icons: HashSet<&str> = (manual.iter())
        .flat_map(|(_, subs)| subs.iter().map(|(from, _)| *from))
        .collect();

    let mut matched = HashSet::new();
    let auto = (manifest.rules.auto.iter())
        .filter(|rule| applies(&rule.conditions))
        .map(|rule| {
            let subs = glyphs.keys().filter_map(|glyph| {
                let (icon, variant) = split_variant(glyph.as_str());
                let required = rule.substitutions.get(variant)?.as_ref();
                let is_match = glyphs.contains_key(icon)
                    && !manual_icons.contains(icon)
                    && required.is_none_or(|v| glyphs.contains_key(format!("{icon}.{v}").as_str()))
                    && matched.insert(glyph);
                is_match.then_some((icon, glyph.as_str()))
            });
            (&rule.conditions, subs.collect::<Vec<_>>())
        });

    let rules: Vec<Rule> = (auto.chain(manual.iter().cloned()))
        .filter(|(_, subs)| !subs.is_empty())
        .map(|(conditions, subs)| Rule {
            conditions: vec![(conditions.iter()).map(to_ir_condition).collect()],
            substitutions: (subs.into_iter())
                .map(|(from, to)| Substitution {
                    replace: from.into(),
                    with: to.into(),
                })
                .collect(),
        })
        .collect();
    (!rules.is_empty()).then(|| VariableFeature {
        features: vec![Tag::new(b"rclt")],
        rules,
    })
}

fn to_ir_condition((&axis, &(min, max)): (&Tag, &(Option<f64>, Option<f64>))) -> Condition {
    Condition::new(axis, min.map(DesignCoord::new), max.map(DesignCoord::new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::masters::DesignSpace;
    use crate::testing::{font, manifest, squares};
    use serde_json::{Value, json};

    fn target(glyphs: Value) -> Value {
        json!({ "targets": { "icons": { "output": "", "glyphs": glyphs } } })
    }

    fn select(names: &[&str], manifest: &Manifest, codepoints: &CodepointMap) -> TargetGlyphs {
        let font = font(&squares(names));
        select_glyphs(&font, manifest, &manifest.targets["icons"], codepoints)
    }

    /// Names of the glyphs that the target gets, and of their drawings if they are different.
    fn picks(names: &[&str], changes: Value) -> Vec<String> {
        let glyphs = select(names, &manifest(changes), &CodepointMap::new());
        (glyphs.iter())
            .map(|(name, glyph)| match names[glyph.source] {
                drawing if drawing == name.as_str() => drawing.to_owned(),
                drawing => format!("{name} from {drawing}"),
            })
            .collect()
    }

    #[test]
    fn leaves_out_glyphs() {
        let names = [
            "home",
            "home.fill",
            "home.round-fill",
            "home.rounded",
            "star",
            "star.fill",
        ];
        assert_eq!(picks(&names, json!({})), names);
        assert_eq!(
            picks(&names, target(json!({ "exclude_glyphs": ["home"] }))),
            ["star", "star.fill"]
        );
        assert_eq!(
            picks(
                &names,
                target(json!({ "exclude_variants": ["fill", "round"] }))
            ),
            ["home", "home.rounded", "star"]
        );
    }

    #[test]
    fn leaves_out_variants_where_there_is_a_better_one() {
        assert_eq!(
            picks(
                &[
                    "home",
                    "home.draft",
                    "home.draft-fill",
                    "home.final-fill",
                    "star",
                    "star.draft"
                ],
                target(json!({ "superseded_variants": { "draft": "final" } }))
            ),
            ["home", "home.final-fill", "star", "star.draft"]
        );
    }

    #[test]
    fn promotes_variants_in_order() {
        let names = [
            "a",
            "a.fill",
            "a.round",
            "a.round-fill",
            "b",
            "b.round",
            "b.sharp",
            "c",
        ];
        assert_eq!(
            picks(&names, target(json!({ "promote_variants": ["round"] }))),
            [
                "a from a.round",
                "a.fill from a.round-fill",
                "b from b.round",
                "b.sharp",
                "c"
            ]
        );
        // The target decides before its preset.
        assert_eq!(
            picks(
                &names,
                json!({
                    "presets": { "round": { "promote_variants": ["round"] } },
                    "targets": { "icons": {
                        "output": "",
                        "preset": "round",
                        "glyphs": { "promote_variants": ["sharp"] },
                    } },
                })
            ),
            [
                "a from a.round",
                "a.fill from a.round-fill",
                "b from b.sharp",
                "c"
            ]
        );
    }

    #[test]
    fn assigns_codepoints() {
        let listed = [
            ("home", '\u{E001}'),
            ("10k", '\u{E002}'),
            ("house", '\u{E003}'),
            ("star", '\u{E004}'),
            ("x", '\u{E005}'),
        ];
        let listed = listed.map(|(name, codepoint)| (name.to_owned(), vec![codepoint]));
        let glyphs = select(
            &[
                "x=x",
                "home=\u{F001}",
                "home.fill",
                "_10k",
                "star.round=\u{F002}",
                "star",
                "moon",
            ],
            &manifest(json!({
                "aliases": { "house": "home", "star": "home", "sun": "home", "gone": "nowhere" },
                "targets": { "icons": { "output": "", "glyphs": { "promote_variants": ["round"] } } },
            })),
            &listed.into_iter().collect(),
        );
        let codepoints: Vec<(&str, &[u32])> = (glyphs.iter())
            .map(|(name, glyph)| (name.as_str(), glyph.codepoints.as_slice()))
            .collect();
        let expected: [(&str, &[u32]); 6] = [
            // Characters to type with keep their own.
            ("x", &[0x78]),
            ("home", &[0xE001, 0xE003]),
            ("home.fill", &[]),
            ("_10k", &[0xE002]),
            ("star", &[0xE004]),
            ("moon", &[]),
        ];
        assert_eq!(codepoints, expected);
    }

    #[test]
    fn writes_ligatures_for_names_that_can_be_typed() {
        let names = [
            "h=h",
            "o=o",
            "m=m",
            "e=e",
            "k=k",
            "one=1",
            "zero=0",
            "underscore=_",
            "home",
            "home.fill",
            "_10k",
            "star",
            "mo_ho",
            "o_o",
        ];
        let manifest = manifest(json!({
            "aliases": {
                "h": "home",
                "hoo": "home",
                "hee": "home",
                "home": "mo_ho",
                "moo": "home",
                "mee": "missing",
            },
            "codepoint_only_aliases": ["hee"],
            "targets": { "icons": { "output": "", "glyphs": { "exclude_glyphs": ["moo", "o_o"] } } },
        }));
        let glyphs = select(&names, &manifest, &CodepointMap::new());
        assert_eq!(
            ligatures(&manifest, &manifest.targets["icons"], &glyphs),
            "\
languagesystem DFLT dflt;
languagesystem latn dflt;
feature rlig {
  sub h o m e by \\home;
  sub h o o by \\home;
  sub m o underscore h o by \\mo_ho;
  sub one zero k by \\_10k;
} rlig;
"
        );
    }

    #[test]
    fn picks_the_first_rule_for_each_variant() {
        let names = [
            "a",
            "a.fill",
            "b",
            "b.sharp",
            "b.sharp-fill",
            "c",
            "c.sharp",
            "d",
            "d.fill",
            "d.special",
            "e.fill",
        ];
        let rules = |dropped: &str| {
            let manifest = manifest(json!({
                "rules": {
                    "manual": {
                        "special": { "if": { "wght": [600, null] }, "sub": { "d": "d.special" } },
                        "missing": { "if": { "wght": [600, null] }, "sub": { "d": "nowhere" } },
                    },
                    "auto": [
                        { "if": { "FILL": [99, null] }, "substitutions": { "fill": null } },
                        { "if": { "FILL": [null, 99] }, "substitutions": { "sharp": "sharp-fill" } },
                        { "if": { "wght": [null, 500] }, "substitutions": { "sharp": null } },
                    ],
                },
            }));
            let axes = DesignSpace::new(&font(&squares(&names)), &manifest)
                .unwrap()
                .axes;
            let axes = axes
                .iter()
                .filter(|axis| axis.tag != dropped)
                .cloned()
                .collect();
            let glyphs = select(&names, &manifest, &CodepointMap::new());
            let rules = variations(&manifest, &axes, &glyphs).unwrap().rules;
            rules.iter().map(describe).collect::<Vec<_>>()
        };
        assert_eq!(
            rules(""),
            [
                "FILL 99..: a > a.fill",
                "FILL ..99: b > b.sharp",
                "wght ..500: c > c.sharp",
                "wght 600..: d > d.special",
            ]
        );
        assert_eq!(
            rules("wght"),
            [
                "FILL 99..: a > a.fill, d > d.fill",
                "FILL ..99: b > b.sharp"
            ]
        );
    }

    fn describe(rule: &Rule) -> String {
        let value = |v: Option<DesignCoord>| v.map_or(String::new(), |v| v.to_f64().to_string());
        let conditions: Vec<_> = (rule.conditions.iter().flatten())
            .map(|c| format!("{} {}..{}", c.axis, value(c.min), value(c.max)))
            .collect();
        let substitutions: Vec<_> = (rule.substitutions.iter())
            .map(|s| format!("{} > {}", s.replace, s.with))
            .collect();
        format!("{}: {}", conditions.join(", "), substitutions.join(", "))
    }
}
