//! Standard `.nam` codepoint namelist loader (`0xE88A home`).

use crate::error::{Error, Result};
use crate::files::Files;
use glyphs_reader::FileReader;
use regex::RegexSet;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Map of normalized icon glyph name -> sorted, deduplicated Unicode scalar codepoints.
///
/// Single-character ASCII glyph names (e.g. `a`..`z`) are ignored on insertion so ligature input
/// characters retain the source font's native `cmap` entries, and glyph names starting with an
/// ASCII digit are prefixed with `_` (e.g. `10k` -> `_10k`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CodepointMap(HashMap<String, Vec<u32>>);

impl CodepointMap {
    /// Creates an empty [`CodepointMap`].
    #[must_use]
    pub fn new() -> Self {
        Self(HashMap::new())
    }

    /// Creates an empty [`CodepointMap`] with at least `capacity` buckets.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self(HashMap::with_capacity(capacity))
    }

    /// Returns the number of mapped glyph names.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if no glyph names are mapped.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the sorted, deduplicated codepoints assigned to `name`, if present.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&[u32]> {
        self.0.get(name).map(Vec::as_slice)
    }

    /// Returns `true` if `name` has at least one assigned codepoint.
    #[must_use]
    pub fn contains_key(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    /// Validates `cp` as a Unicode scalar value (rejecting surrogates and values above
    /// `U+10FFFF`), skips single-character ASCII glyph names, normalizes leading digits (`10k` ->
    /// `_10k`), and inserts `cp` in sorted, deduplicated order.
    pub fn insert(&mut self, raw_name: &str, cp: u32) -> Result<()> {
        if char::from_u32(cp).is_none() {
            return Err(Error::InvalidConfig(format!(
                "Codepoint U+{cp:04X} for '{raw_name}' is not a valid Unicode scalar value"
            )));
        }
        self.insert_valid(raw_name, cp);
        Ok(())
    }

    /// Loads a `.nam` codepoints file using `files`.
    pub fn load_nam(path: &Path, files: &(dyn FileReader + Sync)) -> Result<Self> {
        let content = Files(files).read_to_string(path)?;
        Self::parse_nam(&content, path)
    }

    /// Parses a standard `.nam` namelist (`0xE88A home` or `U+E88A home`, ignoring `#` and `%%`
    /// comment lines, single-character ASCII glyph names, and optional trailing comments).
    pub fn parse_nam(content: &str, source: &Path) -> Result<Self> {
        let estimated_entries = content.bytes().filter(|&b| b == b'\n').count();
        content.lines().enumerate().try_fold(
            Self::with_capacity(estimated_entries),
            |mut map, (line_idx, raw_line)| {
                if let Some((raw_name, cp)) = parse_nam_line(raw_line, line_idx + 1, source)? {
                    map.insert_valid(raw_name, cp);
                }
                Ok(map)
            },
        )
    }

    /// Moves codepoints assigned to alias glyph names onto their canonical terminal target glyphs,
    /// resolving multi-hop chains (`a -> b -> target`) regardless of iteration order, skipping
    /// aliases whose terminal target does not satisfy `target_exists`, and leaving cyclic chains
    /// untouched. Returns the normalized alias keys whose entries were removed.
    pub(crate) fn merge_aliases<'a, I, F>(
        &mut self,
        aliases: I,
        target_exists: F,
    ) -> HashSet<String>
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
        F: Fn(&str) -> bool,
    {
        let mut map: HashMap<Cow<'a, str>, Cow<'a, str>> = HashMap::new();
        for (a, t) in aliases {
            map.entry(normalize_glyph_name(a))
                .or_insert_with(|| normalize_glyph_name(t));
        }
        let max_hops = map.len();
        let mut removed = HashSet::new();
        for alias in map.keys() {
            let Some(target) =
                resolve_alias_chain(alias.as_ref(), max_hops, |k| map.get(k).map(Cow::as_ref))
            else {
                continue;
            };
            if target == alias.as_ref() || is_ignored_glyph_name(target) || !target_exists(target) {
                continue;
            }
            let Some(alias_cps) = self.0.remove(alias.as_ref()) else {
                continue;
            };
            removed.insert(alias.as_ref().to_owned());
            if let Some(cps) = self.0.get_mut(target) {
                for cp in alias_cps {
                    insert_sorted_unique(cps, cp);
                }
            } else {
                self.0.insert(target.to_owned(), alias_cps);
            }
        }
        removed
    }

    fn insert_valid(&mut self, raw_name: &str, cp: u32) {
        if is_ignored_glyph_name(raw_name) {
            return;
        }
        match normalize_glyph_name(raw_name) {
            Cow::Owned(key) => {
                self.0
                    .entry(key)
                    .and_modify(|cps| insert_sorted_unique(cps, cp))
                    .or_insert_with(|| vec![cp]);
            }
            Cow::Borrowed(key) => {
                if let Some(cps) = self.0.get_mut(key) {
                    insert_sorted_unique(cps, cp);
                } else {
                    self.0.insert(key.to_owned(), vec![cp]);
                }
            }
        }
    }
}

/// Follows `start` through `next` until a terminal key (not mapped by `next`), returning `None`
/// if the path exceeds `max_hops` (indicating a cycle in a map of `max_hops` entries).
pub(crate) fn resolve_alias_chain<'a, F>(
    start: &'a str,
    max_hops: usize,
    mut next: F,
) -> Option<&'a str>
where
    F: FnMut(&str) -> Option<&'a str>,
{
    let mut cur = start;
    let mut steps = 0;
    while let Some(target) = next(cur) {
        steps += 1;
        if steps > max_hops {
            return None;
        }
        cur = target;
    }
    Some(cur)
}

/// Prefixes glyph names starting with an ASCII digit with `_` (e.g. `10k` -> `_10k`).
#[must_use]
pub(crate) fn normalize_glyph_name(raw: &str) -> Cow<'_, str> {
    if raw.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        let mut normalized = String::with_capacity(raw.len() + 1);
        normalized.push('_');
        normalized.push_str(raw);
        Cow::Owned(normalized)
    } else {
        Cow::Borrowed(raw)
    }
}

/// Returns `true` if `alias` (or its leading-digit normalized equivalent `10k` <-> `_10k`) matches
/// `excluded_glyphs` or `exclude_regex`.
#[must_use]
pub(crate) fn is_alias_excluded(
    alias: &str,
    excluded_glyphs: &HashSet<&str>,
    exclude_regex: Option<&RegexSet>,
) -> bool {
    let matches_name = |name: &str| {
        excluded_glyphs.contains(name) || exclude_regex.is_some_and(|re| re.is_match(name))
    };
    if matches_name(alias) {
        return true;
    }
    let normalized = normalize_glyph_name(alias);
    if normalized != alias && matches_name(&normalized) {
        return true;
    }
    alias
        .strip_prefix('_')
        .filter(|s| s.as_bytes().first().is_some_and(u8::is_ascii_digit))
        .is_some_and(matches_name)
}

fn is_ignored_glyph_name(raw_name: &str) -> bool {
    raw_name.is_empty() || (raw_name.len() == 1 && raw_name.is_ascii())
}

fn strip_inline_comment(line: &str) -> &str {
    let cut = match (line.find('#'), line.find("%%")) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => return line,
    };
    &line[..cut]
}

fn parse_nam_line<'a>(
    raw_line: &'a str,
    line_num: usize,
    source: &Path,
) -> Result<Option<(&'a str, u32)>> {
    let line = strip_inline_comment(raw_line).trim();
    if line.is_empty() {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let (Some(cp_token), Some(raw_name)) = (parts.next(), parts.next()) else {
        return Err(Error::InvalidConfig(format!(
            "Incomplete .nam entry '{line}' at {}:{line_num} (expected '<codepoint> <glyph_name>')",
            source.display(),
        )));
    };
    let hex = strip_codepoint_prefix(cp_token);
    if hex.starts_with('+') {
        return Err(Error::InvalidConfig(format!(
            "Invalid codepoint '{cp_token}' at {}:{line_num}: unexpected '+' sign",
            source.display(),
        )));
    }
    let cp = u32::from_str_radix(hex, 16).map_err(|e| {
        Error::InvalidConfig(format!(
            "Invalid codepoint '{cp_token}' at {}:{line_num}: {e}",
            source.display(),
        ))
    })?;
    if char::from_u32(cp).is_none() {
        return Err(Error::InvalidConfig(format!(
            "Codepoint {cp_token} is not a valid Unicode scalar value at {}:{line_num}",
            source.display(),
        )));
    }
    Ok(Some((raw_name, cp)))
}

fn strip_codepoint_prefix(token: &str) -> &str {
    match token.as_bytes() {
        [b'0', b'x' | b'X', ..] | [b'U' | b'u', b'+', ..] => &token[2..],
        _ => token,
    }
}

fn insert_sorted_unique(cps: &mut Vec<u32>, cp: u32) {
    if let Err(pos) = cps.binary_search(&cp) {
        cps.insert(pos, cp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_glyph_name() {
        assert_eq!(normalize_glyph_name("10k"), "_10k");
        assert!(matches!(normalize_glyph_name("10k"), Cow::Owned(_)));
        assert_eq!(normalize_glyph_name("alarm"), "alarm");
        assert!(matches!(normalize_glyph_name("alarm"), Cow::Borrowed(_)));
    }

    #[test]
    fn test_parse_nam_and_validation() {
        let nam = r#"
%% header comment
# standard comment
0xe951 10k
0x0061 a
U+E855 alarm
0xE190 access_alarm
0xE855 alarm
"#;
        let mut map = CodepointMap::parse_nam(nam, Path::new("icons.nam")).expect("parse nam");
        assert!(!map.contains_key("a"));
        assert_eq!(map.get("_10k"), Some([0xE951].as_slice()));
        assert_eq!(map.get("alarm"), Some([0xE855].as_slice()));
        assert_eq!(map.len(), 3);

        let removed = map.merge_aliases([("access_alarm", "alarm")], |_| true);
        assert_eq!(removed, HashSet::from(["access_alarm".to_owned()]));
        assert!(!map.contains_key("access_alarm"));
        assert_eq!(map.get("alarm"), Some([0xE190, 0xE855].as_slice()));
        assert_eq!(map.len(), 2);

        // Strips unspaced inline `#` and `%%` comments before splitting.
        let inline = CodepointMap::parse_nam(
            "0xE856 alarm_a#trailing\n0xE857 alarm_b%%also_trailing\n",
            Path::new("inline.nam"),
        )
        .expect("parse inline comments");
        assert_eq!(inline.get("alarm_a"), Some([0xE856].as_slice()));
        assert_eq!(inline.get("alarm_b"), Some([0xE857].as_slice()));
        assert_eq!(inline.len(), 2);

        // Rejects incomplete single-token lines, `0xE88A %% comment`, surrogates, and invalid hex.
        assert!(CodepointMap::parse_nam("0xE859\n", Path::new("bad.nam")).is_err());
        assert!(CodepointMap::parse_nam("garbage\n", Path::new("bad.nam")).is_err());
        assert!(CodepointMap::parse_nam("0xE88A %% comment\n", Path::new("bad.nam")).is_err());
        assert!(CodepointMap::parse_nam("0xE88A # comment\n", Path::new("bad.nam")).is_err());

        // Rejects UTF-16 surrogates, out-of-range values, and invalid hex.
        assert!(CodepointMap::parse_nam("0xD800 surrogate\n", Path::new("bad.nam")).is_err());
        assert!(CodepointMap::parse_nam("0xDFFF surrogate\n", Path::new("bad.nam")).is_err());
        assert!(CodepointMap::parse_nam("0x110000 bad_cp\n", Path::new("bad.nam")).is_err());
        assert!(CodepointMap::parse_nam("not_hex bad_cp\n", Path::new("bad.nam")).is_err());
        assert!(CodepointMap::parse_nam("+E88A bad_cp\n", Path::new("bad.nam")).is_err());
        assert!(CodepointMap::parse_nam("0x+E88A bad_cp\n", Path::new("bad.nam")).is_err());
        assert!(CodepointMap::parse_nam("U++E88A bad_cp\n", Path::new("bad.nam")).is_err());

        let mut direct = CodepointMap::with_capacity(2);
        assert!(direct.is_empty());
        assert!(direct.insert("surrogate", 0xD800).is_err());
        direct.insert("home", 0xE88A).expect("insert home");
        direct.insert("home", 0xE100).expect("insert second cp");
        direct.insert("home", 0xE88A).expect("dedup cp");
        assert_eq!(direct.get("home"), Some([0xE100, 0xE88A].as_slice()));
    }

    #[test]
    fn test_merge_aliases_chains_and_cycles() {
        let mut map = CodepointMap::new();
        map.insert("alias_a", 0xE001).unwrap();
        map.insert("alias_b", 0xE002).unwrap();
        map.insert("target", 0xE003).unwrap();
        map.insert("cyc_1", 0xE010).unwrap();
        map.insert("cyc_2", 0xE011).unwrap();
        map.insert("self_loop", 0xE012).unwrap();

        // Downstream hop appears before upstream hop.
        let removed = map.merge_aliases(
            [
                ("alias_b", "target"),
                ("alias_a", "alias_b"),
                ("cyc_1", "cyc_2"),
                ("cyc_2", "cyc_1"),
                ("self_loop", "self_loop"),
            ],
            |_| true,
        );
        assert_eq!(
            removed,
            HashSet::from(["alias_a".to_owned(), "alias_b".to_owned()])
        );
        assert!(!map.contains_key("alias_a"));
        assert!(!map.contains_key("alias_b"));
        assert_eq!(map.get("target"), Some([0xE001, 0xE002, 0xE003].as_slice()));
        assert_eq!(map.get("cyc_1"), Some([0xE010].as_slice()));
        assert_eq!(map.get("cyc_2"), Some([0xE011].as_slice()));
        assert_eq!(map.get("self_loop"), Some([0xE012].as_slice()));

        // First-wins on normalized collision; single-byte ASCII targets are skipped.
        let mut coll = CodepointMap::new();
        coll.insert("10k_dup", 0xE100).unwrap();
        coll.insert("to_ascii", 0xE101).unwrap();
        let rem = coll.merge_aliases(
            [
                ("10k_dup", "first"),
                ("_10k_dup", "second"),
                ("to_ascii", "a"),
            ],
            |_| true,
        );
        assert!(rem.contains("_10k_dup"));
        assert!(!rem.contains("to_ascii"));
        assert_eq!(coll.get("first"), Some([0xE100].as_slice()));
        assert!(!coll.contains_key("second"));
        assert!(!coll.contains_key("a"));
        assert_eq!(coll.get("to_ascii"), Some([0xE101].as_slice()));

        // Alias whose terminal target does not exist keeps its codepoints.
        let mut missing = CodepointMap::new();
        missing.insert("alias_a", 0xE200).unwrap();
        let rem_missing = missing.merge_aliases([("alias_a", "excluded_b")], |t| t == "other");
        assert!(rem_missing.is_empty());
        assert_eq!(missing.get("alias_a"), Some([0xE200].as_slice()));
        assert!(!missing.contains_key("excluded_b"));
    }

    #[test]
    fn test_is_alias_excluded_normalizes_leading_digits_and_regex() {
        let excluded = HashSet::from(["_10k", "20k", "foo"]);
        let regex = RegexSet::new([r"^legacy_", r"^_30k$", r"^40k$"]).unwrap();
        assert!(is_alias_excluded("10k", &excluded, None));
        assert!(is_alias_excluded("_10k", &excluded, None));
        assert!(is_alias_excluded("20k", &excluded, None));
        assert!(is_alias_excluded("_20k", &excluded, None));
        assert!(!is_alias_excluded("_foo", &excluded, None));
        assert!(is_alias_excluded(
            "legacy_home",
            &HashSet::new(),
            Some(&regex)
        ));
        assert!(is_alias_excluded("30k", &HashSet::new(), Some(&regex)));
        assert!(is_alias_excluded("_40k", &HashSet::new(), Some(&regex)));
        assert!(!is_alias_excluded("50k", &excluded, Some(&regex)));
    }
}
