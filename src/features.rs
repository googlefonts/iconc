//! Generic OpenType icon feature generators: `rlig` ligatures and `rclt` feature variations.

use crate::error::Result;
use crate::nam::{
    is_alias_excluded, normalize_codepoint_key, normalize_glyph_name, resolve_alias_chain,
};
use crate::space::{ManualRuleConfig, SpaceRule, parse_conditions};
use fontdrasil::types::GlyphName;
use indexmap::IndexMap;
use regex::RegexSet;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

const IGNORED_UTILITY_GLYPHS: &[&str] = &[
    "space",
    "uni00A0",
    "uni000A",
    "period",
    "CR",
    "underscore",
    "hyphen",
];
const DIGITS: [&str; 10] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
];
const PREFIXED_DIGITS: [&str; 10] = [
    "digit_zero",
    "digit_one",
    "digit_two",
    "digit_three",
    "digit_four",
    "digit_five",
    "digit_six",
    "digit_seven",
    "digit_eight",
    "digit_nine",
];

/// Declarative configuration for generating OpenType `rlig` ligature substitutions.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LigatureConfig {
    /// Ligature alias map (`alias_name -> target_glyph`).
    #[serde(default)]
    pub aliases: IndexMap<String, String>,
    /// Aliases whose codepoints are merged into `cmap` but omitted from GSUB ligatures.
    #[serde(default)]
    pub codepoint_only_aliases: Vec<String>,
}

/// Automatic suffix-driven `rclt` rule specification.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AutoVariationRule {
    /// Axis tag -> `[min, max]` bounds in design-space coordinates (either bound may be `null`).
    #[serde(rename = "if")]
    pub conditions: IndexMap<String, [Option<f64>; 2]>,
    /// Map of `check_suffix -> optional required_sibling_suffix` (without leading `.`).
    pub substitutions: IndexMap<String, Option<String>>,
}

/// Declarative OpenType `rclt` feature variation rules (`manual` explicit rules + `auto` suffix
/// rules).
///
/// Any base glyph targeted by `manual` rules is automatically skipped by `auto` rules so manual
/// overrides never collide with suffix-generated substitutions.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VariationRuleConfig {
    /// Explicit per-glyph manual variation rules (evaluated after `auto`).
    #[serde(default)]
    pub manual: Vec<ManualRuleConfig>,
    /// Suffix-driven automatic variation rules.
    #[serde(default)]
    pub auto: Vec<AutoVariationRule>,
}

/// Generates an AFDKO `features.fea` string defining `rlig` ligatures for `glyph_names` and `cfg`,
/// excluding any aliases matching `excluded_names`, `exclude_regex`, or
/// `cfg.codepoint_only_aliases`.
pub(crate) fn generate_ligatures_fea<S: AsRef<str>>(
    glyph_names: &[S],
    cfg: &LigatureConfig,
    excluded_names: &HashSet<&str>,
    exclude_regex: Option<&RegexSet>,
) -> String {
    let glyph_set: HashSet<&str> = glyph_names.iter().map(AsRef::as_ref).collect();
    let use_digit_prefix = glyph_set.contains("digit_zero") || !glyph_set.contains("zero");
    let codepoint_only: HashSet<Cow<'_, str>> = cfg
        .codepoint_only_aliases
        .iter()
        .map(|s| normalize_glyph_name(s))
        .collect();

    let glyph_entries = glyph_names.iter().filter_map(|g| {
        let name = g.as_ref();
        (is_ligature_eligible(name, use_digit_prefix) && is_valid_fea_glyph_name(name))
            .then(|| (expand_ligature_tokens(name, true, use_digit_prefix), name))
    });
    let mut normalized_aliases: HashMap<Cow<'_, str>, Cow<'_, str>> = HashMap::new();
    for (a, t) in &cfg.aliases {
        if !is_alias_excluded(a, excluded_names, exclude_regex)
            && let Some(norm_a) = normalize_codepoint_key(a)
        {
            normalized_aliases
                .entry(norm_a)
                .or_insert_with(|| normalize_glyph_name(t));
        }
    }
    let max_hops = normalized_aliases.len();
    let alias_entries = cfg.aliases.keys().filter_map(|alias| {
        let norm_alias = normalize_codepoint_key(alias)?;
        if codepoint_only.contains(norm_alias.as_ref())
            || is_alias_excluded(alias, excluded_names, exclude_regex)
            || !is_ligature_eligible(alias, use_digit_prefix)
        {
            return None;
        }
        let first_target = normalized_aliases
            .get(norm_alias.as_ref())
            .map(Cow::as_ref)?;
        let target = resolve_alias_chain(first_target, max_hops, |k| {
            normalized_aliases.get(k).map(Cow::as_ref)
        })?;
        if target == norm_alias.as_ref() {
            return None;
        }
        let resolved_target = glyph_set
            .get(target)
            .copied()
            .filter(|name| is_valid_fea_glyph_name(name))?;
        Some((
            expand_ligature_tokens(alias, true, use_digit_prefix),
            resolved_target,
        ))
    });

    // `write_fonts::LigatureSubBuilder` sorts each `LigatureSet` by descending component count and
    // splits GSUB LookupType 4 subtables automatically; deduplicate by expanded token sequence
    // (keeping the first / glyph entry) and sort for stable `.fea`.
    let mut seen_tokens: HashSet<String> = HashSet::new();
    let mut entries: Vec<(String, &str)> = glyph_entries
        .chain(alias_entries)
        .filter(|(tokens, _)| seen_tokens.insert(tokens.clone()))
        .collect();
    entries.sort_unstable();

    let mut out = String::with_capacity(entries.len() * 48 + 192);
    out.push_str("languagesystem DFLT dflt;\nlanguagesystem latn dflt;\n\nfeature rlig {\n");
    for (tokens, glyph_name) in entries {
        let _ = writeln!(out, "\tsub {tokens} by \\{glyph_name};");
    }
    out.push_str("} rlig;");
    out
}

/// Generates Tag-keyed [`SpaceRule`] entries from `glyph_names` and `auto`, skipping any base
/// glyph present in `manual_bases`.
pub(crate) fn generate_variation_rules<S: AsRef<str>>(
    glyph_names: &[S],
    auto: &[AutoVariationRule],
    manual_bases: &HashSet<&str>,
) -> Result<Vec<SpaceRule>> {
    if auto.is_empty() {
        return Ok(Vec::new());
    }

    let glyph_names_set: HashSet<&str> = glyph_names.iter().map(AsRef::as_ref).collect();
    let suffixed_candidates: Vec<(&str, &str, &str)> = glyph_names
        .iter()
        .filter_map(|g| {
            let glyph_name = g.as_ref();
            let (base_name, Some(suffix)) = crate::split_glyph_base(glyph_name) else {
                return None;
            };
            (!manual_bases.contains(base_name) && glyph_names_set.contains(base_name))
                .then_some((glyph_name, base_name, suffix))
        })
        .collect();
    let suffixed_pairs: HashSet<(&str, &str)> = if auto
        .iter()
        .any(|r| r.substitutions.values().any(Option::is_some))
    {
        suffixed_candidates
            .iter()
            .map(|&(_, base, suffix)| (base, suffix))
            .collect()
    } else {
        HashSet::new()
    };

    let mut processed_glyphs: HashSet<&str> = HashSet::with_capacity(suffixed_candidates.len());
    auto.iter()
        .filter_map(|rule| match parse_conditions(&rule.conditions) {
            Err(err) => Some(Err(err)),
            Ok(conditions) => {
                let substitutions: Vec<(GlyphName, GlyphName)> = suffixed_candidates
                    .iter()
                    .filter_map(|&(glyph_name, base_name, suffix)| {
                        let trigger_suffix = rule.substitutions.get(suffix)?;
                        let trigger_present = trigger_suffix
                            .as_deref()
                            .is_none_or(|trigger| suffixed_pairs.contains(&(base_name, trigger)));
                        (trigger_present && processed_glyphs.insert(glyph_name))
                            .then(|| (GlyphName::from(base_name), GlyphName::from(glyph_name)))
                    })
                    .collect();
                (!substitutions.is_empty()).then_some(Ok(SpaceRule {
                    conditions,
                    substitutions,
                }))
            }
        })
        .collect()
}

/// Expands an icon name into space-separated AFDKO glyph tokens (e.g. `home_app` ->
/// `h o m e underscore a p p`, `arrow-left` -> `a r r o w hyphen l e f t`).
fn expand_ligature_tokens(
    input: &str,
    strip_leading_underscore: bool,
    use_digit_prefix: bool,
) -> String {
    let s = if strip_leading_underscore {
        input.strip_prefix('_').unwrap_or(input)
    } else {
        input
    };
    let mut out = String::with_capacity(s.len() * 3 + 16);
    for (idx, ch) in s.chars().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        match ch {
            '_' => out.push_str("underscore"),
            '-' => out.push_str("hyphen"),
            '0'..='9' => {
                let d = (ch as u32 - '0' as u32) as usize;
                out.push_str(if use_digit_prefix {
                    PREFIXED_DIGITS[d]
                } else {
                    DIGITS[d]
                });
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Returns `true` if `name` can be emitted as `\<name>` in AFDKO `.fea` and parsed back as a
/// single `GlyphName` token by `fea-rs`.
///
/// Matches `fea-rs`'s `validate_glyph_name` intersected with its lexer's `eat_ident` (which splits
/// on `*` and `+` as special tokens, lexes `\<digits>` as `Kind::Cid`, and lexes leading `-` as
/// `Kind::Hyphen` or `Kind::Number`).
fn is_valid_fea_glyph_name(name: &str) -> bool {
    if matches!(name, ".notdef" | ".null") {
        return true;
    }
    let Some((&first, rest)) = name.as_bytes().split_first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && rest.iter().all(|&b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'^' | b'|' | b'~')
        })
}

fn is_ligature_eligible(name: &str, use_digit_prefix: bool) -> bool {
    let stripped = name.strip_prefix('_').unwrap_or(name);
    let is_digit_glyph = if use_digit_prefix {
        name.starts_with("digit_") && PREFIXED_DIGITS.contains(&name)
    } else {
        DIGITS.contains(&name)
    };
    !(name.is_empty()
        || !name.is_ascii()
        || stripped.is_empty()
        || stripped.len() == 1
        || !stripped
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        || IGNORED_UTILITY_GLYPHS.contains(&name)
        || is_digit_glyph)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_expand_ligature_tokens() {
        for (input, strip, prefix, expected) in [
            ("home_2", false, true, "h o m e underscore digit_two"),
            ("home_2", false, false, "h o m e underscore two"),
            ("arrow-left", false, false, "a r r o w hyphen l e f t"),
            ("_10k", true, true, "digit_one digit_zero k"),
            ("__", false, true, "underscore underscore"),
        ] {
            assert_eq!(expand_ligature_tokens(input, strip, prefix), expected);
        }
    }

    #[test]
    fn test_generate_ligatures_fea_and_keyword_escaping() {
        let lig_cfg = LigatureConfig {
            aliases: IndexMap::from([
                ("house".to_owned(), "home".to_owned()),
                ("hidden_alias".to_owned(), "home".to_owned()),
                ("cp_only".to_owned(), "home".to_owned()),
            ]),
            codepoint_only_aliases: vec!["cp_only".to_owned()],
        };
        let excluded: HashSet<&str> = ["hidden_alias"].into_iter().collect();
        let fea = generate_ligatures_fea(
            &[
                ".notdef",
                "home",
                "home.fill",
                "a",
                "A",
                "space",
                "hyphen",
                "arrow-left",
                "digit_zero",
                "language",
                "device",
                "mark",
                "_10k",
                "a_b",
                "ab",
                "a-b",
            ],
            &lig_cfg,
            &excluded,
            None,
        );
        assert!(fea.contains("sub h o m e by \\home;"));
        assert!(fea.contains("sub h o u s e by \\home;"));
        assert!(fea.contains("sub a r r o w hyphen l e f t by \\arrow-left;"));
        assert!(fea.contains("sub l a n g u a g e by \\language;"));
        assert!(fea.contains("sub d e v i c e by \\device;"));
        assert!(fea.contains("sub m a r k by \\mark;"));
        assert!(fea.contains("sub digit_one digit_zero k by \\_10k;"));
        assert!(
            fea.find("sub a b by \\ab;").unwrap() < fea.find("sub a hyphen b by \\a-b;").unwrap()
        );
        assert!(
            fea.find("sub a hyphen b by \\a-b;").unwrap()
                < fea.find("sub a underscore b by \\a_b;").unwrap()
        );
        for omitted in [
            "home.fill",
            "hidden_alias",
            "cp_only",
            "by \\a;",
            "by \\A;",
            "by \\space;",
            "by \\hyphen;",
            "by \\digit_zero;",
        ] {
            assert!(!fea.contains(omitted), "unexpected '{omitted}' in fea");
        }
    }

    #[test]
    fn test_digit_name_eligibility_and_alias_chains() {
        let lig_cfg = LigatureConfig {
            aliases: IndexMap::from([
                ("alias_b".to_owned(), "home".to_owned()),
                ("alias_a".to_owned(), "alias_b".to_owned()),
                ("cyc_a".to_owned(), "cyc_b".to_owned()),
                ("cyc_b".to_owned(), "cyc_a".to_owned()),
            ]),
            codepoint_only_aliases: vec![],
        };
        let excluded = HashSet::new();
        // With `digit_zero` present (`use_digit_prefix == true`), `one` is an icon glyph.
        let fea_prefixed = generate_ligatures_fea(
            &["digit_zero", "digit_one", "one", "home"],
            &lig_cfg,
            &excluded,
            None,
        );
        assert!(fea_prefixed.contains("sub o n e by \\one;"));
        assert!(!fea_prefixed.contains("by \\digit_one;"));
        assert!(fea_prefixed.contains("sub a l i a s underscore a by \\home;"));
        assert!(fea_prefixed.contains("sub a l i a s underscore b by \\home;"));
        assert!(!fea_prefixed.contains("c y c"));

        // Without `digit_zero` (`use_digit_prefix == false`), `one` is a utility digit glyph.
        let fea_unprefixed =
            generate_ligatures_fea(&["zero", "one", "home"], &lig_cfg, &excluded, None);
        assert!(!fea_unprefixed.contains("by \\one;"));
    }

    #[test]
    fn test_leading_digit_aliases_dedup_and_regex_exclusion() {
        let lig_cfg = LigatureConfig {
            aliases: IndexMap::from([
                ("10k_old".to_owned(), "10k".to_owned()),
                ("_10k_legacy".to_owned(), "10k".to_owned()),
                ("10k_dup".to_owned(), "10k".to_owned()),
                ("_10k_dup".to_owned(), "star".to_owned()),
                ("home".to_owned(), "_10k".to_owned()),
                ("10k_cp_only".to_owned(), "home".to_owned()),
                ("20k".to_owned(), "home".to_owned()),
                ("regex_drop".to_owned(), "home".to_owned()),
            ]),
            codepoint_only_aliases: vec!["_10k_cp_only".to_owned()],
        };
        let excluded = HashSet::from(["_20k"]);
        let regex = RegexSet::new([r"^regex_"]).unwrap();
        let fea = generate_ligatures_fea(
            &["digit_zero", "_10k", "home", "star", "_a", "_", "café"],
            &lig_cfg,
            &excluded,
            Some(&regex),
        );
        assert!(fea.contains("sub digit_one digit_zero k underscore o l d by \\_10k;"));
        assert!(fea.contains("sub digit_one digit_zero k underscore l e g a c y by \\_10k;"));
        // Deduplication: `home` glyph beats `home -> _10k` alias; first `10k_dup` wins over `_10k_dup -> star`.
        assert_eq!(fea.matches("sub h o m e by ").count(), 1);
        assert!(fea.contains("sub h o m e by \\home;"));
        assert_eq!(
            fea.matches("sub digit_one digit_zero k underscore d u p by ")
                .count(),
            1
        );
        assert!(fea.contains("sub digit_one digit_zero k underscore d u p by \\_10k;"));
        // Exclusions: `_20k` excludes `20k`; regex excludes `regex_drop`; normalized codepoint-only skips ligature.
        assert!(!fea.contains("digit_two digit_zero k"));
        assert!(!fea.contains("r e g e x"));
        assert!(!fea.contains("c p underscore o n l y"));
        assert!(!fea.contains("\\_a;"));
        assert!(!fea.contains("\\_;"));
        assert!(!fea.contains("café"));
    }

    #[test]
    fn test_generate_variation_rules_triggers_and_auto_ignores_manual_bases() {
        let rule_cfg = VariationRuleConfig {
            manual: vec![ManualRuleConfig {
                name: None,
                conditions: IndexMap::from([("FILL".to_owned(), [Some(99.0), None])]),
                sub: IndexMap::from([("special".to_owned(), "special.alt".to_owned())]),
            }],
            auto: vec![
                AutoVariationRule {
                    conditions: IndexMap::from([("FILL".to_owned(), [None, Some(99.0)])]),
                    substitutions: IndexMap::from([(
                        "sharp".to_owned(),
                        Some("sharp-fill".to_owned()),
                    )]),
                },
                AutoVariationRule {
                    conditions: IndexMap::from([("FILL".to_owned(), [None, Some(100.0)])]),
                    substitutions: IndexMap::from([("sharp".to_owned(), None)]),
                },
                AutoVariationRule {
                    conditions: IndexMap::from([("FILL".to_owned(), [Some(99.0), None])]),
                    substitutions: IndexMap::from([("fill".to_owned(), None)]),
                },
            ],
        };
        let manual_bases = HashSet::from(["special"]);
        let rules = generate_variation_rules(
            &[
                "home",
                "home.fill",
                "paired",
                "paired.sharp",
                "paired.sharp-fill",
                "solo",
                "solo.sharp",
                "orphan.fill",
                "special",
                "special.fill",
            ],
            &rule_cfg.auto,
            &manual_bases,
        )
        .expect("generate rules");

        assert_eq!(rules.len(), 3);
        assert_eq!(
            rules[0].substitutions,
            vec![(GlyphName::from("paired"), GlyphName::from("paired.sharp"))]
        );
        assert_eq!(
            rules[1].substitutions,
            vec![(GlyphName::from("solo"), GlyphName::from("solo.sharp"))]
        );
        assert_eq!(
            rules[2].substitutions,
            vec![(GlyphName::from("home"), GlyphName::from("home.fill"))]
        );
    }

    #[test]
    fn test_deny_unknown_fields_on_feature_configs() {
        assert!(serde_json::from_str::<LigatureConfig>(r#"{"unknown": 1}"#).is_err());
        assert!(serde_json::from_str::<VariationRuleConfig>(r#"{"unknown": []}"#).is_err());
        assert!(serde_json::from_str::<AutoVariationRule>(r#"{"if": {}, "extra": 1}"#).is_err());
    }

    #[test]
    fn test_is_ligature_eligible_rejects_unmapped_punctuation() {
        for bad in [
            "a+b",
            "a/b",
            "a;b",
            "a#b",
            "a{b}",
            "a b",
            "home.fill",
            ".notdef",
        ] {
            assert!(
                !is_ligature_eligible(bad, true),
                "expected ineligible: {bad}"
            );
        }
        for good in ["home", "arrow_back", "arrow-left", "_10k", "A1_b-2"] {
            assert!(
                is_ligature_eligible(good, true),
                "expected eligible: {good}"
            );
        }
    }

    #[test]
    fn test_is_valid_fea_glyph_name_matches_fea_rs() {
        for good in [
            "home",
            "Home_1",
            "_10k",
            "_-ab",
            "a-b",
            "home.fill",
            "a:b",
            "a^b",
            "a|b",
            "a~b",
            ".notdef",
            ".null",
        ] {
            assert!(is_valid_fea_glyph_name(good), "expected valid: {good}");
        }
        for bad in [
            "",
            "1",
            "12",
            "10k",
            "10k.fill",
            "-ab",
            "-1",
            ".foo",
            ".notdef.alt",
            "a+b",
            "a*b",
            "a/b",
            "a b",
            "a;b",
            "a#b",
            "café",
        ] {
            assert!(!is_valid_fea_glyph_name(bad), "expected invalid: {bad}");
        }
    }

    #[test]
    fn test_unrepresentable_fea_glyph_names_are_skipped_in_rlig() {
        let lig_cfg = LigatureConfig {
            aliases: IndexMap::from([
                ("ten_k".to_owned(), "10k".to_owned()),
                ("ten_k_norm".to_owned(), "_10k".to_owned()),
                ("ten_k_fill".to_owned(), "10k.fill".to_owned()),
                ("dash_icon".to_owned(), "-ab".to_owned()),
                ("plus_icon".to_owned(), "a+b".to_owned()),
                ("star_icon".to_owned(), "a*b".to_owned()),
                ("dot_icon".to_owned(), ".foo".to_owned()),
                ("notdef_icon".to_owned(), ".notdef".to_owned()),
                ("one_icon".to_owned(), "_1".to_owned()),
                ("10k_to_home".to_owned(), "home".to_owned()),
            ]),
            codepoint_only_aliases: vec![],
        };
        let excluded = HashSet::new();
        let fea = generate_ligatures_fea(
            &[
                ".notdef",
                "digit_zero",
                "10k",
                "10k.fill",
                "1",
                "12",
                "-ab",
                "_-ab",
                "a+b",
                "a*b",
                ".foo",
                "home",
            ],
            &lig_cfg,
            &excluded,
            None,
        );
        for omitted in [
            "\\10k",
            "\\10k.fill",
            "\\1;",
            "\\12;",
            "\\-ab",
            "\\a+b",
            "\\a*b",
            "\\.foo",
            "t e n underscore k",
            "d a s h underscore i c o n",
            "p l u s underscore i c o n",
            "s t a r underscore i c o n",
            "d o t underscore i c o n",
        ] {
            assert!(
                !fea.contains(omitted),
                "unexpected '{omitted}' in fea:\n{fea}"
            );
        }
        assert!(fea.contains("sub hyphen a b by \\_-ab;"));
        assert!(fea.contains("sub n o t d e f underscore i c o n by \\.notdef;"));
        // Leading-digit alias *keys* remain eligible when targeting a valid FEA glyph name.
        assert!(
            fea.contains("sub digit_one digit_zero k underscore t o underscore h o m e by \\home;")
        );

        // When `_10k` is exported (alone or alongside `10k`), `_10k` emits `rlig` and wins.
        let both = generate_ligatures_fea(
            &["digit_zero", "10k", "_10k", "_10k.fill"],
            &lig_cfg,
            &excluded,
            None,
        );
        assert!(both.contains("sub digit_one digit_zero k by \\_10k;"));
        assert!(both.contains("sub t e n underscore k by \\_10k;"));
        assert!(both.contains("sub t e n underscore k underscore f i l l by \\_10k.fill;"));
        assert!(!both.contains("\\10k"));

        // Normalized self-loop `10k -> _10k` and any lasso into it are ignored as cycles,
        // matching `CodepointMap::merge_aliases`.
        let self_loop_cfg = LigatureConfig {
            aliases: IndexMap::from([
                ("10k".to_owned(), "_10k".to_owned()),
                ("ten_k".to_owned(), "10k".to_owned()),
            ]),
            codepoint_only_aliases: vec![],
        };
        let self_loop_fea = generate_ligatures_fea(
            &["digit_zero", "10k", "_10k"],
            &self_loop_cfg,
            &excluded,
            None,
        );
        assert!(self_loop_fea.contains("sub digit_one digit_zero k by \\_10k;"));
        assert!(!self_loop_fea.contains("\\10k;"));
        assert!(!self_loop_fea.contains("t e n underscore k"));
    }

    #[test]
    fn test_generate_ligatures_skips_single_byte_ascii_digit_alias_keys() {
        let excluded = HashSet::new();

        // `"1": "home"` is ignored and does not enter the alias chain map.
        let hijack_cfg = LigatureConfig {
            aliases: IndexMap::from([
                ("1".to_owned(), "home".to_owned()),
                ("from_one".to_owned(), "_1".to_owned()),
            ]),
            codepoint_only_aliases: vec![],
        };
        let hijack_fea =
            generate_ligatures_fea(&["digit_zero", "_1", "home"], &hijack_cfg, &excluded, None);
        assert!(hijack_fea.contains("sub f r o m underscore o n e by \\_1;"));
        assert_eq!(hijack_fea.matches("by \\home;").count(), 1);
        assert!(hijack_fea.contains("sub h o m e by \\home;"));
        assert!(!hijack_fea.contains("f r o m underscore o n e by \\home;"));

        // `"1"` must not shadow `"_1"` in `{"1": "home", "_1": "star"}`.
        let shadow_cfg = LigatureConfig {
            aliases: IndexMap::from([
                ("1".to_owned(), "home".to_owned()),
                ("_1".to_owned(), "star".to_owned()),
                ("alias_1".to_owned(), "_1".to_owned()),
            ]),
            codepoint_only_aliases: vec![],
        };
        let shadow_fea = generate_ligatures_fea(
            &["digit_zero", "_1", "home", "star"],
            &shadow_cfg,
            &excluded,
            None,
        );
        assert!(shadow_fea.contains("sub a l i a s underscore digit_one by \\star;"));
        assert!(!shadow_fea.contains("a l i a s underscore digit_one by \\home;"));

        // `"1": "_1"` must not create a self-loop cancelling `one_icon -> _1`.
        let chain_cfg = LigatureConfig {
            aliases: IndexMap::from([
                ("one_icon".to_owned(), "_1".to_owned()),
                ("1".to_owned(), "_1".to_owned()),
            ]),
            codepoint_only_aliases: vec![],
        };
        let chain_fea = generate_ligatures_fea(&["digit_zero", "_1"], &chain_cfg, &excluded, None);
        assert!(chain_fea.contains("sub o n e underscore i c o n by \\_1;"));
    }
}
