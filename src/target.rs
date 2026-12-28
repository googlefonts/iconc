//! What one target takes from the source: axes, glyphs, ligatures, and substitution rules.

use crate::codepoints::CodepointMap;
use crate::manifest::{Conditions, GlyphFilter, Manifest, Target};
use crate::masters::DesignSpace;
use fontdrasil::coords::UserCoord;
use fontdrasil::types::{Axes, GlyphName};
use fontir::ir::{Condition, Rule, Substitution, VariableFeature};
use glyphs_reader::Font;
use indexmap::IndexMap;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

/// What a target takes from the source.
#[derive(Debug)]
pub(crate) struct TargetPlan {
    pub axes: Axes,
    pub glyphs: TargetGlyphs,
    pub variations: Option<VariableFeature>,
    /// Feature code.
    pub ligatures: String,
}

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

/// All spellings of an icon's name: `_10k` and `10k` mean the same icon in every file.
fn spellings(name: &str) -> impl Iterator<Item = String> {
    let typed = typed_name(name);
    let is_digit = typed.starts_with(|c: char| c.is_ascii_digit());
    (is_digit.then(|| format!("_{typed}")).into_iter()).chain([typed.to_owned()])
}

/// The glyph that the manifest calls `name`.
fn find_glyph(glyphs: &TargetGlyphs, name: &str) -> Option<GlyphName> {
    spellings(name).find_map(|name| {
        let (glyph, _) = glyphs.get_key_value(name.as_str())?;
        Some(glyph.clone())
    })
}

impl TargetPlan {
    pub(crate) fn new(
        font: &Font,
        space: &DesignSpace,
        manifest: &Manifest,
        target: &Target,
        codepoints: &CodepointMap,
    ) -> Self {
        let axes: Axes = (space.axes.iter())
            .filter(|axis| !axis.is_point() && !target.drop_axes.contains(&axis.tag))
            .cloned()
            .collect();
        let mut glyphs = select_glyphs(font, manifest, target, codepoints);
        let variations = apply_rules(manifest, target, &space.axes, &axes, &mut glyphs);
        let ligatures = ligatures(manifest, target, &glyphs);
        Self {
            axes,
            glyphs,
            variations,
            ligatures,
        }
    }
}

/// Whether `names` matches `name` in either `_10k` or `10k` spelling.
fn contains_name(names: &HashSet<String>, name: &str) -> bool {
    spellings(name).any(|name| names.contains(&name))
}

impl GlyphFilter {
    /// Whether this leaves out an icon or alias.
    fn excludes_name(&self, name: &str) -> bool {
        contains_name(&self.exclude_glyphs, name)
    }

    /// Whether this suppresses the ligature for an alias while keeping its codepoint.
    fn suppresses_ligature(&self, name: &str) -> bool {
        contains_name(&self.codepoint_only_aliases, name)
    }

    /// Whether this leaves out `variant` of an `icon` that has `all_variants`.
    fn excludes(&self, icon: &str, variant: &str, all_variants: &[&str]) -> bool {
        let has = |variants: &[&str], base: &String| {
            (variants.iter()).any(|variant| extension(variant, base).is_some())
        };
        self.excludes_name(icon)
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

/// The aliases that `target` does not leave out, as people type them, with the glyphs of their
/// icons.
fn aliases<'a>(
    manifest: &'a Manifest,
    target: &Target,
    glyphs: &TargetGlyphs,
) -> Vec<(&'a str, GlyphName)> {
    let filters = filters(manifest, target);
    (manifest.aliases.iter())
        .filter(|(alias, _)| !filters.iter().any(|filter| filter.excludes_name(alias)))
        .filter_map(|(alias, icon)| Some((typed_name(alias), find_glyph(glyphs, icon)?)))
        .collect()
}

/// Appends `codepoints` to `target`, skipping any already present while preserving order.
fn extend_unique(target: &mut Vec<u32>, codepoints: impl IntoIterator<Item = u32>) {
    for codepoint in codepoints {
        if !target.contains(&codepoint) {
            target.push(codepoint);
        }
    }
}

/// Picks and names the glyphs of a target, and assigns their codepoints.
fn select_glyphs(
    font: &Font,
    manifest: &Manifest,
    target: &Target,
    codepoints: &CodepointMap,
) -> TargetGlyphs {
    let listed = |name: &str| {
        let listed = spellings(name).find_map(|name| codepoints.get(&name))?;
        Some(listed.iter().map(|&codepoint| u32::from(codepoint)))
    };
    let drawn = |name: &str| Some(&font.glyphs.get(name)?.unicode).filter(|u| !u.is_empty());
    let mut glyphs: TargetGlyphs = (pick_drawings(font, &filters(manifest, target)).into_iter())
        .map(|(source, name)| {
            let own = drawn(&name).or_else(|| drawn(&font.glyph_order[source]));
            let own = own.cloned().unwrap_or_default();
            let mut codepoints = Vec::new();
            match listed(&name) {
                Some(listed) if !is_text(&own) => extend_unique(&mut codepoints, listed),
                _ => extend_unique(&mut codepoints, own),
            }
            (GlyphName::from(name), TargetGlyph { source, codepoints })
        })
        .collect();
    for (alias, glyph) in aliases(manifest, target, &glyphs) {
        if find_glyph(&glyphs, alias).is_none()
            && let Some(listed) = listed(alias)
        {
            extend_unique(&mut glyphs[&glyph].codepoints, listed);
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
fn ligatures(manifest: &Manifest, target: &Target, glyphs: &TargetGlyphs) -> String {
    let characters: HashMap<u32, String> = (glyphs.iter())
        .filter_map(|(name, glyph)| Some((in_features(name.as_str())?, glyph)))
        .flat_map(|(name, glyph)| glyph.codepoints.iter().map(move |&c| (c, name.clone())))
        .collect();
    let icons = (glyphs.iter())
        .filter(|(name, glyph)| !name.as_str().contains('.') && !glyph.is_text())
        .map(|(name, _)| (typed_name(name.as_str()), name.clone()));
    let filters = filters(manifest, target);
    let aliases = (aliases(manifest, target, glyphs).into_iter()).filter(|(alias, _)| {
        !filters
            .iter()
            .any(|filter| filter.suppresses_ligature(alias))
    });

    // An icon keeps its name when an alias claims it too.
    let mut ligatures: BTreeMap<String, String> = BTreeMap::new();
    for (name, glyph) in icons.chain(aliases) {
        // Characters without a glyph cannot be typed.
        let input = (name.chars()).map(|c| Some(characters.get(&u32::from(c))?.as_str()));
        let input: Option<Vec<&str>> = input.collect();
        if let Some(input) = input.filter(|input| input.len() > 1)
            && let Some(glyph) = in_features(glyph.as_str())
        {
            ligatures.entry(input.join(" ")).or_insert(glyph);
        }
    }
    let mut code = String::new();
    for &(script, language) in &manifest.features.languagesystems {
        let script = script.to_string();
        let language = language.to_string();
        let _ = writeln!(
            code,
            "languagesystem {} {};",
            script.trim_end(),
            language.trim_end()
        );
    }
    let feature = manifest.features.ligatures.to_string();
    let feature = feature.trim_end();
    let _ = writeln!(code, "feature {feature} {{");
    for (input, glyph) in ligatures {
        let _ = writeln!(code, "  sub {input} by {glyph};");
    }
    let _ = writeln!(code, "}} {feature};");
    code
}

/// How feature code refers to a glyph, or `None` if it cannot.
fn in_features(name: &str) -> Option<String> {
    let is_valid = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && (name.chars()).all(|c| c.is_ascii_alphanumeric() || "._-:^|~".contains(c));
    // Without the backslash, names like `by` are keywords.
    is_valid.then(|| format!("\\{name}"))
}

/// Glyphs, each with the one that replaces it.
type Substitutions = Vec<(GlyphName, GlyphName)>;

/// What is left of `conditions` when only `axes` vary, and the others in `space` are at their
/// default. `None` if they are false there.
fn conditions_on(axes: &Axes, conditions: &Conditions, space: &Axes) -> Option<Vec<Condition>> {
    let mut left = Vec::new();
    for (&tag, &(min, max)) in conditions {
        let axis = space.get(&tag)?;
        let [min, max] = [min, max].map(|limit| limit.map(UserCoord::new));
        if axes.contains(&tag) {
            let [min, max] = [min, max].map(|limit| Some(limit?.to_design(&axis.converter)));
            left.push(Condition::new(tag, min, max));
        } else if min.is_some_and(|min| axis.default < min)
            || max.is_some_and(|max| axis.default > max)
        {
            return None;
        }
    }
    Some(left)
}

/// Applies the rules, and returns the part that depends on `axes`.
///
/// The others in `space` are at their default. If a rule is always true then, its icons get the
/// drawings of their variants. Variants that no rule needs any more go away.
fn apply_rules(
    manifest: &Manifest,
    target: &Target,
    space: &Axes,
    axes: &Axes,
    glyphs: &mut TargetGlyphs,
) -> Option<VariableFeature> {
    let manual: Vec<(_, Substitutions)> = (manifest.rules.manual.values())
        .map(|rule| {
            let subs = (rule.sub.iter()).filter_map(|(from, to)| {
                Some((find_glyph(glyphs, from)?, find_glyph(glyphs, to)?))
            });
            (conditions_on(axes, &rule.conditions, space), subs.collect())
        })
        .collect();
    let manual_icons: HashSet<GlyphName> = (manual.iter())
        .filter(|(conditions, _)| conditions.is_some())
        .flat_map(|(_, subs)| subs.iter().map(|(from, _)| from.clone()))
        .collect();

    let mut auto: Vec<_> = (manifest.rules.auto.iter())
        .map(|rule| (conditions_on(axes, &rule.conditions, space), rule))
        .collect();
    // The first rule for a variant gets it, unless it is never true.
    auto.sort_by_key(|(conditions, _)| conditions.is_none());
    let mut matched = HashSet::new();
    let mut unused = HashSet::new();
    let mut rules: Vec<(_, Substitutions)> = Vec::new();
    for (conditions, rule) in auto {
        let mut subs = Vec::new();
        for glyph in glyphs.keys() {
            let (icon, variant) = split_variant(glyph.as_str());
            let has = |variant| glyphs.contains_key(format!("{icon}.{variant}").as_str());
            if variant == rule.variant
                && glyphs.contains_key(icon)
                && rule.requires.as_ref().is_none_or(has)
                && matched.insert(glyph.clone())
            {
                if manual_icons.contains(icon) {
                    // `manual` rules override `auto` rules for this icon; prune the skipped
                    // variant unless a manual rule, alias, or codepoint keeps it.
                    unused.insert(glyph.clone());
                } else {
                    subs.push((GlyphName::from(icon), glyph.clone()));
                }
            }
        }
        rules.push((conditions, subs));
    }
    rules.extend(manual);

    let mut variations = Vec::new();
    let mut drawings = HashMap::new();
    let mut used: HashSet<GlyphName> = (aliases(manifest, target, glyphs).into_iter())
        .map(|(_, glyph)| glyph)
        .collect();
    for (conditions, subs) in rules {
        if let Some(conditions) = conditions.clone().filter(|left| !left.is_empty()) {
            used.extend(
                subs.iter()
                    .flat_map(|(from, to)| [from.clone(), to.clone()]),
            );
            variations.push(Rule {
                conditions: vec![conditions.into_iter().collect()],
                substitutions: (subs.into_iter())
                    .map(|(replace, with)| Substitution { replace, with })
                    .collect(),
            });
            continue;
        }
        for (from, to) in subs {
            if conditions.is_some() {
                drawings.entry(from).or_insert(glyphs[&to].source);
            }
            unused.insert(to);
        }
    }
    for (icon, source) in drawings {
        glyphs[&icon].source = source;
    }
    glyphs.retain(|name, glyph| {
        !unused.contains(name)
            || used.contains(name)
            || !glyph.codepoints.is_empty()
            || !name.as_str().contains('.')
    });
    variations.retain(|rule| !rule.substitutions.is_empty());
    (!variations.is_empty()).then(|| VariableFeature {
        features: vec![manifest.features.rules],
        rules: variations,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::masters::DesignSpace;
    use crate::testing::{font, manifest, squares};
    use fontdrasil::coords::DesignCoord;
    use fontdrasil::types::Tag;
    use serde_json::{Value, json};

    fn target(glyphs: Value) -> Value {
        json!({ "targets": { "icons": { "output": "Icons.ttf", "glyphs": glyphs } } })
    }

    fn plan(names: &[&str], changes: Value, codepoints: &CodepointMap) -> TargetPlan {
        let m = manifest(changes);
        let f = font(&squares(names));
        let space = DesignSpace::new(&f, &m).unwrap();
        TargetPlan::new(&f, &space, &m, &m.targets["icons"], codepoints)
    }

    /// Names of the glyphs that the target gets, and of their drawings if they are different.
    fn picks(names: &[&str], changes: Value) -> Vec<String> {
        let glyphs = plan(names, changes, &CodepointMap::new()).glyphs;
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
            picks(
                &["_10k", "_10k.fill"],
                target(json!({ "exclude_glyphs": ["10k"] }))
            ),
            [""; 0]
        );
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
                        "output": "Icons.ttf",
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
    fn assigns_codepoints_including_leading_digit_aliases() {
        let listed = [
            ("home", '\u{E001}'),
            ("10k", '\u{E002}'),
            ("house", '\u{E003}'),
            ("star", '\u{E004}'),
            ("x", '\u{E005}'),
            ("ten_k", '\u{E006}'),
        ];
        let listed = listed.map(|(name, codepoint)| (name.to_owned(), vec![codepoint]));
        let glyphs = plan(
            &[
                "x=x",
                "home=\u{F001}",
                "home.fill",
                "_10k",
                "star.round=\u{F002}",
                "star",
                "moon",
            ],
            json!({
                "aliases": {
                    "house": "home",
                    "star": "home",
                    "sun": "home",
                    "gone": "nowhere",
                    "ten_k": "10k",
                },
                "targets": { "icons": { "output": "Icons.ttf", "glyphs": { "promote_variants": ["round"] } } },
            }),
            &listed.into_iter().collect(),
        )
        .glyphs;
        let codepoints: Vec<(&str, &[u32])> = (glyphs.iter())
            .map(|(name, glyph)| (name.as_str(), glyph.codepoints.as_slice()))
            .collect();
        let expected: [(&str, &[u32]); 6] = [
            // Characters to type with keep their own.
            ("x", &[0x78]),
            ("home", &[0xE001, 0xE003]),
            ("home.fill", &[]),
            ("_10k", &[0xE002, 0xE006]),
            ("star", &[0xE004]),
            ("moon", &[]),
        ];
        assert_eq!(codepoints, expected);
    }

    #[test]
    fn deduplicates_codepoints_on_the_same_glyph() {
        let listed = CodepointMap::from([
            ("home".to_owned(), vec!['\u{E001}', '\u{E001}']),
            ("house".to_owned(), vec!['\u{E001}', '\u{E002}']),
            ("dwelling".to_owned(), vec!['\u{E002}', '\u{E003}']),
        ]);
        let glyphs = plan(
            &["home"],
            json!({
                "aliases": {
                    "house": "home",
                    "dwelling": "home",
                },
            }),
            &listed,
        )
        .glyphs;
        assert_eq!(glyphs["home"].codepoints, [0xE001, 0xE002, 0xE003]);
    }

    #[test]
    fn writes_ligatures_for_valid_typable_names() {
        let names = [
            "h=h",
            "o=o",
            "m=m",
            "e=e",
            "k=k",
            "a=a",
            "b=b",
            "by=y",
            "9=9",
            "plus=+",
            "one=1",
            "zero=0",
            "underscore=_",
            "home",
            "home.fill",
            "_10k",
            "10k",
            "a+b",
            "key",
            "k9",
            "star",
            "mo_ho",
            "o_o",
        ];
        let target_plan = plan(
            &names,
            json!({
                "aliases": {
                    "h": "home",
                    "hoo": "home",
                    "hee": "home",
                    "home": "mo_ho",
                    "moo": "home",
                    "mee": "missing",
                    "ten_k": "10k",
                },
                "targets": {
                    "icons": {
                        "output": "Icons.ttf",
                        "glyphs": {
                            "exclude_glyphs": ["moo", "o_o"],
                            "codepoint_only_aliases": ["hee"],
                        },
                    },
                },
            }),
            &CodepointMap::new(),
        );
        assert_eq!(
            target_plan.ligatures,
            "\
languagesystem DFLT dflt;
languagesystem latn dflt;
feature rlig {
  sub \\h \\o \\m \\e by \\home;
  sub \\h \\o \\o by \\home;
  sub \\k \\e \\by by \\key;
  sub \\m \\o \\underscore \\h \\o by \\mo_ho;
  sub \\one \\zero \\k by \\_10k;
} rlig;
"
        );
    }

    #[test]
    fn uses_configured_feature_and_languagesystem_tags() {
        let target_plan = plan(
            &["h=h", "o=o", "m=m", "e=e", "home", "home.fill"],
            json!({
                "features": {
                    "ligatures": "liga",
                    "rules": "rvrn",
                    "languagesystems": [["DFLT", "dflt"], ["arab", "ARA"]],
                },
                "rules": {
                    "auto": [{ "if": { "FILL": [0.99, null] }, "variant": "fill" }],
                },
            }),
            &CodepointMap::new(),
        );
        assert_eq!(
            target_plan.ligatures,
            "\
languagesystem DFLT dflt;
languagesystem arab ARA;
feature liga {
  sub \\h \\o \\m \\e by \\home;
} liga;
"
        );
        assert_eq!(
            target_plan.variations.unwrap().features,
            [Tag::new(b"rvrn")]
        );
    }

    #[test]
    fn suppresses_codepoint_only_aliases_per_target_and_preset() {
        let codepoints = CodepointMap::from([
            ("old_home".to_owned(), vec!['\u{E002}']),
            ("secret".to_owned(), vec!['\u{E003}']),
        ]);
        let font = font(&squares(&[
            "h=h",
            "o=o",
            "m=m",
            "e=e",
            "s=s",
            "c=c",
            "r=r",
            "t=t",
            "l=l",
            "d=d",
            "underscore=_",
            "home",
        ]));
        let manifest = manifest(json!({
            "aliases": {
                "old_home": "home",
                "secret": "home",
            },
            "presets": {
                "restricted": { "codepoint_only_aliases": ["secret"] },
            },
            "targets": {
                "full": { "output": "Full.ttf" },
                "public": {
                    "output": "Public.ttf",
                    "preset": "restricted",
                    "glyphs": { "codepoint_only_aliases": ["old_home"] },
                },
            },
        }));
        let space = DesignSpace::new(&font, &manifest).unwrap();

        let full = TargetPlan::new(
            &font,
            &space,
            &manifest,
            &manifest.targets["full"],
            &codepoints,
        );
        assert_eq!(full.glyphs["home"].codepoints, vec![0xE002, 0xE003]);
        assert!(
            full.ligatures
                .contains(r"\o \l \d \underscore \h \o \m \e by \home;")
        );
        assert!(full.ligatures.contains(r"\s \e \c \r \e \t by \home;"));

        let public = TargetPlan::new(
            &font,
            &space,
            &manifest,
            &manifest.targets["public"],
            &codepoints,
        );
        assert_eq!(public.glyphs["home"].codepoints, vec![0xE002, 0xE003]);
        assert!(
            !public
                .ligatures
                .contains(r"\o \l \d \underscore \h \o \m \e")
        );
        assert!(!public.ligatures.contains(r"\s \e \c \r \e \t"));
        assert!(public.ligatures.contains(r"\h \o \m \e by \home;"));
    }

    #[test]
    fn treats_both_spellings_of_a_leading_digit_the_same() {
        for (a, b) in [
            ("10k", "10k"),
            ("10k", "_10k"),
            ("_10k", "10k"),
            ("_10k", "_10k"),
        ] {
            let listed = CodepointMap::from([(b.to_owned(), vec!['\u{E002}'])]);
            let plan = |icons: &[&str], changes| {
                plan(
                    &[&["one=1", "zero=0", "k=k"], icons].concat(),
                    changes,
                    &listed,
                )
            };
            let aliases = json!({ a: "home" });
            let codepoint_only = json!({
                "icons": { "output": "Icons.ttf", "glyphs": { "codepoint_only_aliases": [b] } }
            });
            let excluding =
                json!({ "icons": { "output": "Icons.ttf", "glyphs": { "exclude_glyphs": [b] } } });
            // The icon that people get when they type `10k`, and the one with its codepoint.
            for (icons, changes, typed, encoded) in [
                (
                    &["home"][..],
                    json!({ "aliases": aliases }),
                    "home;",
                    "home",
                ),
                (
                    &["home"],
                    json!({ "aliases": aliases, "targets": codepoint_only }),
                    "",
                    "home",
                ),
                (
                    &["home"],
                    json!({ "aliases": aliases, "targets": excluding }),
                    "",
                    "",
                ),
                // An icon keeps its name and codepoint when an alias claims them too.
                (
                    &["home", "_10k"],
                    json!({ "aliases": aliases }),
                    "_10k;",
                    "_10k",
                ),
            ] {
                let plan = plan(icons, changes);
                let ligature = (plan.ligatures.lines())
                    .find_map(|line| line.strip_prefix(r"  sub \one \zero \k by \"));
                assert_eq!(ligature.unwrap_or_default(), typed);
                let found: Vec<&str> = (plan.glyphs.iter())
                    .filter(|(_, glyph)| glyph.codepoints.contains(&0xE002))
                    .map(|(name, _)| name.as_str())
                    .collect();
                assert_eq!(found.join(" "), encoded);
            }

            let fill = json!({ "if": { "wght": [600, null] }, "sub": { a: format!("{b}.fill") } });
            let plan = plan(
                &["_10k", "_10k.fill"],
                json!({ "rules": { "manual": { "fill": fill } } }),
            );
            assert_eq!(
                describe(&plan.variations.unwrap().rules[0]),
                "wght 600..: _10k > _10k.fill"
            );
        }
    }

    #[test]
    fn picks_rules_prunes_dropped_orphans_and_evaluates_dropped_axis_defaults() {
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
            "d.falt",
            "e.fill",
            "f",
            "f.outline",
        ];
        let rules_json = json!({
            "manual": {
                "falt": { "if": { "FILL": [0.99, null], "wght": [null, 500] }, "sub": { "d": "d.falt" } },
                "missing": { "if": { "wght": [600, null] }, "sub": { "d": "nowhere" } },
                "special": { "if": { "wght": [600, null] }, "sub": { "d": "d.special" } },
            },
            "auto": [
                { "if": { "FILL": [0.99, null] }, "variant": "fill" },
                { "if": { "FILL": [null, 0.99] }, "variant": "sharp", "requires": "sharp-fill" },
                { "if": { "wght": [null, 500] }, "variant": "sharp" },
                { "if": { "FILL": [null, 0.5] }, "variant": "outline" },
            ],
        });

        let full = plan(&names, json!({ "rules": rules_json }), &CodepointMap::new());
        let full_rules: Vec<_> = full
            .variations
            .unwrap()
            .rules
            .iter()
            .map(describe)
            .collect();
        assert_eq!(
            full_rules,
            [
                "FILL 99..: a > a.fill",
                "FILL ..99: b > b.sharp",
                "wght ..500: c > c.sharp",
                "FILL ..50: f > f.outline",
                "FILL 99.., wght ..500: d > d.falt",
                "wght 600..: d > d.special",
            ]
        );
        // `d.fill` is skipped by `auto` because `d` has manual rules, and no manual rule, alias,
        // or codepoint references it, so it is pruned.
        assert!(!full.glyphs.contains_key("d.fill"));

        // Without `FILL`, which is 0 by default:
        // - `FILL >= 0.99` is false, so `a.fill` and `d.falt` go away.
        // - `d.fill` is pruned as an unreferenced variant of a manual-rule icon.
        // - `FILL <= 0.99` and `FILL <= 0.5` are always true, so `b` and `f` take the drawings of
        //   their variants, which go away.
        let drop_fill = plan(
            &names,
            json!({
                "rules": rules_json,
                "targets": { "icons": { "output": "Icons.ttf", "drop_axes": ["FILL"] } },
            }),
            &CodepointMap::new(),
        );
        assert!(!drop_fill.glyphs.contains_key("a.fill"));
        assert!(!drop_fill.glyphs.contains_key("d.falt"));
        assert!(!drop_fill.glyphs.contains_key("d.fill"));
        assert!(!drop_fill.glyphs.contains_key("b.sharp"));
        assert!(!drop_fill.glyphs.contains_key("f.outline"));
        assert_eq!(names[drop_fill.glyphs["b"].source], "b.sharp");
        assert_eq!(names[drop_fill.glyphs["f"].source], "f.outline");
        let drop_fill_rules: Vec<_> = drop_fill
            .variations
            .unwrap()
            .rules
            .iter()
            .map(describe)
            .collect();
        assert_eq!(
            drop_fill_rules,
            ["wght ..500: c > c.sharp", "wght 600..: d > d.special"]
        );

        // Without `wght`, which is 400 by default:
        // - `wght >= 600` is false, so `d.special` goes away.
        // - `wght <= 500` is always true. `d.falt` only depends on `FILL` then, and `c` takes the
        //   drawing of `c.sharp`, which goes away.
        let drop_wght = plan(
            &names,
            json!({
                "rules": rules_json,
                "targets": { "icons": { "output": "Icons.ttf", "drop_axes": ["wght"] } },
            }),
            &CodepointMap::new(),
        );
        assert!(!drop_wght.glyphs.contains_key("d.special"));
        assert!(drop_wght.glyphs.contains_key("d.falt"));
        assert!(!drop_wght.glyphs.contains_key("c.sharp"));
        assert_eq!(names[drop_wght.glyphs["c"].source], "c.sharp");
        let drop_wght_rules: Vec<_> = drop_wght
            .variations
            .unwrap()
            .rules
            .iter()
            .map(describe)
            .collect();
        assert_eq!(
            drop_wght_rules,
            [
                "FILL 99..: a > a.fill",
                "FILL ..99: b > b.sharp",
                "FILL ..50: f > f.outline",
                "FILL 99..: d > d.falt",
            ]
        );
    }

    #[test]
    fn replaces_drawings_at_once_when_a_rule_is_always_true() {
        let names = ["a", "b"];
        let glyphs = plan(
            &names,
            json!({
                "rules": { "manual": {
                    "swap": { "if": { "FILL": [null, 0.5] }, "sub": { "a": "b", "b": "a" } },
                } },
                "targets": { "icons": { "output": "Icons.ttf", "drop_axes": ["FILL"] } },
            }),
            &CodepointMap::new(),
        )
        .glyphs;
        assert_eq!(names[glyphs["a"].source], "b");
        assert_eq!(names[glyphs["b"].source], "a");
    }

    #[test]
    fn keeps_glyphs_that_people_can_type() {
        let when_filled = |to| json!({ "if": { "FILL": [0.99, null] }, "sub": { "star": to } });
        let picked = picks(
            &["star", "star.fill", "star.dot", "star_border"],
            json!({
                "aliases": { "solid": "star.fill" },
                "rules": { "manual": {
                    "fill": when_filled("star.fill"),
                    "dot": when_filled("star.dot"),
                    "border": when_filled("star_border"),
                } },
                "targets": { "icons": { "output": "Icons.ttf", "drop_axes": ["FILL"] } },
            }),
        );
        assert_eq!(picked, ["star", "star.fill", "star_border"]);
    }

    #[test]
    fn keeps_manual_icon_variants_referenced_by_rules_aliases_or_codepoints() {
        let rules = json!({
            "manual": {
                "a_manual": { "if": { "wght": [600, null] }, "sub": { "a": "a.fill" } },
                "b_manual": { "if": { "wght": [600, null] }, "sub": { "b": "b.alt" } },
                "c_manual": { "if": { "wght": [600, null] }, "sub": { "c": "c.alt" } },
                "d_manual": { "if": { "wght": [600, null] }, "sub": { "d": "d.alt" } },
            },
            "auto": [
                { "if": { "FILL": [0.99, null] }, "variant": "fill" },
            ],
        });
        let result = plan(
            &[
                "a",
                "a.fill",
                "b",
                "b.alt",
                "b.fill",
                "c",
                "c.alt",
                "c.fill=\u{E001}",
                "d",
                "d.alt",
                "d.fill",
            ],
            json!({
                "aliases": { "b_solid": "b.fill" },
                "rules": rules,
            }),
            &CodepointMap::new(),
        );
        // `a.fill` is kept because a manual rule references it.
        assert!(result.glyphs.contains_key("a.fill"));
        // `b.fill` is kept because an alias targets it.
        assert!(result.glyphs.contains_key("b.fill"));
        // `c.fill` is kept because it carries a codepoint.
        assert!(result.glyphs.contains_key("c.fill"));
        // `d.fill` is pruned because nothing references it.
        assert!(!result.glyphs.contains_key("d.fill"));
    }

    #[test]
    fn simplifies_multi_axis_rule_true_at_dropped_axis_default() {
        let names = ["star", "star.heavy"];
        let dropped = plan(
            &names,
            json!({
                "rules": {
                    "manual": {
                        "heavy_outline": {
                            "if": { "FILL": [null, 0.5], "wght": [600, null] },
                            "sub": { "star": "star.heavy" },
                        },
                    },
                },
                "targets": { "icons": { "output": "Icons.ttf", "drop_axes": ["FILL"] } },
            }),
            &CodepointMap::new(),
        );
        assert!(dropped.glyphs.contains_key("star.heavy"));
        let rules: Vec<_> = dropped
            .variations
            .unwrap()
            .rules
            .iter()
            .map(describe)
            .collect();
        assert_eq!(rules, ["wght 600..: star > star.heavy"]);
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
