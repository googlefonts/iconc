//! Per-target glyph projection: preset merging, exclusions, renames, and sibling exclusions.

use crate::error::{Error, Result};
use crate::manifest::{SiblingExclusion, TargetConfig, TargetPreset};
use crate::nam::is_alias_excluded;
use crate::split_glyph_base;
use indexmap::IndexMap;
use regex::{Regex, RegexSet};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

/// Zero-copy glyph-projection settings merged from a target and its optional preset.
pub(crate) struct ResolvedProjection<'a> {
    pub exclude: Vec<&'a str>,
    pub exclude_glyphs: HashSet<&'a str>,
    pub rename: IndexMap<&'a str, &'a str>,
    pub exclude_siblings: Vec<&'a SiblingExclusion>,
}

/// One surviving glyph after applying projection rules to a source font's glyph order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProjectedGlyph<'a> {
    pub source_idx: usize,
    pub export_name: Cow<'a, str>,
    pub source_name: &'a str,
}

/// Merges a target's glyph-projection rules with its referenced preset without cloning strings
/// (target `rename` rules take priority over preset `rename` fallbacks; exclusions append after
/// preset exclusions).
pub(crate) fn resolve_target_projection<'a>(
    target: &'a TargetConfig,
    presets: &'a IndexMap<String, TargetPreset>,
) -> ResolvedProjection<'a> {
    let preset = target.preset.as_deref().and_then(|name| presets.get(name));
    let exclude = preset
        .into_iter()
        .flat_map(|p| &p.exclude)
        .chain(&target.exclude)
        .map(String::as_str)
        .collect();
    let exclude_glyphs = preset
        .into_iter()
        .flat_map(|p| &p.exclude_glyphs)
        .chain(&target.exclude_glyphs)
        .map(String::as_str)
        .collect();
    let rename = target
        .rename
        .iter()
        .chain(
            preset
                .into_iter()
                .flat_map(|p| &p.rename)
                .filter(|(k, _)| !target.rename.contains_key(k.as_str())),
        )
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let exclude_siblings = preset
        .into_iter()
        .flat_map(|p| &p.exclude_siblings)
        .chain(&target.exclude_siblings)
        .collect();

    ResolvedProjection {
        exclude,
        exclude_glyphs,
        rename,
        exclude_siblings,
    }
}

/// Compiled glyph-projection regexes and exclusion sets ready to project a glyph list (and hand
/// off its compiled `exclude_set` for alias filtering without recompiling).
pub(crate) struct CompiledProjection<'a> {
    exclude_set: Option<RegexSet>,
    exclude_glyphs: &'a HashSet<&'a str>,
    rename_rules: Vec<(Regex, &'a str)>,
    sibling_rules: Vec<(Regex, Regex)>,
}

impl CompiledProjection<'_> {
    /// Applies compiled `exclude`, `exclude_glyphs`, ordered `rename`, and conditional per-base
    /// `exclude_siblings` rules to `glyph_names`.
    pub(crate) fn project<'g, S: AsRef<str>>(
        &self,
        glyph_names: &'g [S],
    ) -> Result<Vec<ProjectedGlyph<'g>>> {
        let identity_prio = self.rename_rules.len();
        let mut winners: HashMap<Cow<'g, str>, (usize, usize, &'g str)> =
            HashMap::with_capacity(glyph_names.len());

        for (idx, raw_gname) in glyph_names.iter().enumerate() {
            let gname = raw_gname.as_ref();
            if self.is_excluded(gname) {
                continue;
            }
            let (matched_prio, export_name) = self.apply_rename(gname, identity_prio)?;
            winners
                .entry(export_name)
                .and_modify(|existing| {
                    if matched_prio < existing.0 {
                        *existing = (matched_prio, idx, gname);
                    }
                })
                .or_insert((matched_prio, idx, gname));
        }

        let mut ordered: Vec<ProjectedGlyph<'g>> = winners
            .into_iter()
            .map(
                |(export_name, (_, source_idx, source_name))| ProjectedGlyph {
                    source_idx,
                    export_name,
                    source_name,
                },
            )
            .collect();
        ordered.sort_unstable_by_key(|g| g.source_idx);
        apply_sibling_exclusions(&mut ordered, &self.sibling_rules);
        Ok(ordered)
    }

    /// Consumes this compiled projection, returning its compiled `exclude` [`RegexSet`] (if any)
    /// so callers can reuse it for alias filtering without compiling the regexes twice.
    pub(crate) fn into_exclude_set(self) -> Option<RegexSet> {
        self.exclude_set
    }

    fn is_excluded(&self, gname: &str) -> bool {
        if !self.exclude_glyphs.is_empty() {
            let (base, _) = split_glyph_base(gname);
            if is_alias_excluded(gname, self.exclude_glyphs, None)
                || (base != gname && is_alias_excluded(base, self.exclude_glyphs, None))
            {
                return true;
            }
        }
        self.exclude_set
            .as_ref()
            .is_some_and(|set| set.is_match(gname))
    }

    fn apply_rename<'g>(
        &self,
        gname: &'g str,
        identity_prio: usize,
    ) -> Result<(usize, Cow<'g, str>)> {
        let (matched_prio, export_name) = self
            .rename_rules
            .iter()
            .enumerate()
            .find_map(|(prio, (re, rep))| match re.replace(gname, *rep) {
                Cow::Owned(renamed) => Some((prio, Cow::Owned(renamed))),
                Cow::Borrowed(_) => None,
            })
            .unwrap_or((identity_prio, Cow::Borrowed(gname)));
        if matched_prio < identity_prio && export_name.is_empty() {
            return Err(Error::InvalidConfig(format!(
                "Rename rule '{}' produced an empty export name for glyph '{gname}'",
                self.rename_rules[matched_prio].0.as_str()
            )));
        }
        Ok((matched_prio, export_name))
    }
}

/// Compiles all regex patterns in `projection` once.
pub(crate) fn compile_projection<'a>(
    projection: &'a ResolvedProjection<'a>,
) -> Result<CompiledProjection<'a>> {
    let exclude_set = (!projection.exclude.is_empty())
        .then(|| {
            RegexSet::new(&projection.exclude)
                .map_err(|e| Error::InvalidConfig(format!("Invalid regex in 'exclude': {e}")))
        })
        .transpose()?;
    let rename_rules: Vec<(Regex, &str)> = projection
        .rename
        .iter()
        .map(|(&pat, &rep)| {
            Regex::new(pat).map(|re| (re, rep)).map_err(|e| {
                Error::InvalidConfig(format!("Invalid regex '{pat}' in 'rename': {e}"))
            })
        })
        .collect::<Result<_>>()?;
    let sibling_rules: Vec<(Regex, Regex)> = projection
        .exclude_siblings
        .iter()
        .map(|&rule| {
            let when_re = Regex::new(&rule.when_present).map_err(|e| {
                Error::InvalidConfig(format!(
                    "Invalid regex '{}' in 'exclude_siblings.when_present': {e}",
                    rule.when_present
                ))
            })?;
            let drop_re = Regex::new(&rule.exclude).map_err(|e| {
                Error::InvalidConfig(format!(
                    "Invalid regex '{}' in 'exclude_siblings.exclude': {e}",
                    rule.exclude
                ))
            })?;
            Ok((when_re, drop_re))
        })
        .collect::<Result<_>>()?;
    Ok(CompiledProjection {
        exclude_set,
        exclude_glyphs: &projection.exclude_glyphs,
        rename_rules,
        sibling_rules,
    })
}

#[cfg(test)]
fn project_glyphs<'g, S: AsRef<str>>(
    glyph_names: &'g [S],
    projection: &ResolvedProjection<'_>,
) -> Result<Vec<ProjectedGlyph<'g>>> {
    compile_projection(projection)?.project(glyph_names)
}

fn apply_sibling_exclusions(
    ordered: &mut Vec<ProjectedGlyph<'_>>,
    sibling_rules: &[(Regex, Regex)],
) {
    for (when_re, drop_re) in sibling_rules {
        let triggered: HashSet<String> = ordered
            .iter()
            .filter(|g| when_re.is_match(&g.export_name))
            .filter_map(|g| {
                let (base, suffix) = split_glyph_base(&g.export_name);
                suffix.map(|_| base.to_owned())
            })
            .collect();
        if !triggered.is_empty() {
            ordered.retain(|g| {
                let (base, suffix) = split_glyph_base(&g.export_name);
                suffix.is_none() || !triggered.contains(base) || !drop_re.is_match(&g.export_name)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_map<'a>(projected: &'a [ProjectedGlyph<'_>]) -> IndexMap<&'a str, &'a str> {
        projected
            .iter()
            .map(|g| (g.export_name.as_ref(), g.source_name))
            .collect()
    }

    #[test]
    fn project_glyphs_exclude_rename_priority_and_siblings() {
        let names = [
            "home",
            "home.alt-outline",
            "home.alt-round",
            "home.alt-round-fill",
            "home.fill",
            "home.primary-sharp",
            "secret",
            "secret.fill",
        ];
        let proj = ResolvedProjection {
            exclude: vec![r"\.primary-"],
            exclude_glyphs: HashSet::from(["secret"]),
            rename: IndexMap::from([
                (r"\.alt-round$", ""),
                (r"\.alt-round-fill$", ".fill"),
                (r"\.alt-outline$", ""),
            ]),
            exclude_siblings: Vec::new(),
        };

        let projected = project_glyphs(&names, &proj).expect("project");
        let map = to_map(&projected);
        assert_eq!(map.get("home"), Some(&"home.alt-round"));
        assert_eq!(map.get("home.fill"), Some(&"home.alt-round-fill"));
        assert!(!map.contains_key("secret"));
        assert!(!map.contains_key("secret.fill"));
        assert!(!map.contains_key("home.primary-sharp"));

        let sib_names = [
            "pin",
            "pin.primary-sharp",
            "pin.fallback-round",
            "pin.fallback-sharp",
            "box",
            "box.fallback-round",
        ];
        let sib_rule = SiblingExclusion {
            when_present: r"\.primary-".into(),
            exclude: r"\.fallback-".into(),
        };
        let sib_proj = ResolvedProjection {
            exclude: Vec::new(),
            exclude_glyphs: HashSet::new(),
            rename: IndexMap::new(),
            exclude_siblings: vec![&sib_rule],
        };
        let sib_projected = project_glyphs(&sib_names, &sib_proj).expect("project siblings");
        let sib_map = to_map(&sib_projected);
        assert!(sib_map.contains_key("pin.primary-sharp"));
        assert!(!sib_map.contains_key("pin.fallback-round"));
        assert!(!sib_map.contains_key("pin.fallback-sharp"));
        assert!(sib_map.contains_key("box.fallback-round"));
    }

    #[test]
    fn resolve_target_projection_target_rename_precedence() {
        let presets = IndexMap::from([(
            "base".to_owned(),
            TargetPreset {
                exclude: vec![r"\.bad$".into()],
                exclude_glyphs: vec!["drop_me".into()],
                rename: IndexMap::from([
                    (r"\.swap$".into(), ".preset".into()),
                    (r"\.extra$".into(), ".kept".into()),
                ]),
                exclude_siblings: Vec::new(),
            },
        )]);
        let target = TargetConfig {
            preset: Some("base".into()),
            rename: IndexMap::from([(r"\.swap$".into(), "".into())]),
            ..TargetConfig::default()
        };
        let resolved = resolve_target_projection(&target, &presets);
        let keys: Vec<&str> = resolved.rename.keys().copied().collect();
        assert_eq!(keys, vec![r"\.swap$", r"\.extra$"]);
        assert_eq!(resolved.rename.get(r"\.swap$"), Some(&""));
    }

    #[test]
    fn project_glyphs_rejects_rename_producing_empty_name() {
        let proj = ResolvedProjection {
            exclude: Vec::new(),
            exclude_glyphs: HashSet::new(),
            rename: IndexMap::from([(r"\.alt$", "")]),
            exclude_siblings: Vec::new(),
        };
        let err = project_glyphs(&[".alt"], &proj).expect_err("empty rename must error");
        assert!(matches!(err, Error::InvalidConfig(_)), "{err:?}");

        // Excluded glyphs are skipped before `rename` runs.
        let excluded_proj = ResolvedProjection {
            exclude: Vec::new(),
            exclude_glyphs: HashSet::from([".alt"]),
            rename: IndexMap::from([(r"\.alt$", "")]),
            exclude_siblings: Vec::new(),
        };
        assert!(
            project_glyphs(&[".alt"], &excluded_proj)
                .unwrap()
                .is_empty()
        );
    }
}
