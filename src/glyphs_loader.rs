//! Loads `.glyphspackage` directories and `.glyphs` files into [`glyphs_reader::Font`] through
//! [`FileProvider`] (supporting both local disks and virtual filesystems).

use crate::error::{Error, Result};
use crate::fileio::FileProvider;
use glyphs_reader::{Font, Plist};
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Loads a `.glyphspackage` directory or `.glyphs` file into a [`glyphs_reader::Font`] through
/// `files` (supporting both local disks and virtual filesystems).
pub(crate) fn load_glyphs_font_with(path: &Path, files: &dyn FileProvider) -> Result<Font> {
    let assembled = match path.extension().and_then(OsStr::to_str) {
        Some("glyphspackage") if files.is_dir(path) => assemble_glyphspackage_plist(path, files)?,
        Some("glyphs") if files.is_file(path) => {
            files.read_to_string(path).map_err(|e| Error::io(path, e))?
        }
        _ => {
            return Err(Error::InvalidConfig(format!(
                "Source must be an existing .glyphspackage directory or .glyphs file: {}",
                path.display()
            )));
        }
    };
    Font::load_from_string(&assembled).map_err(|e| {
        Error::Parse(format!(
            "Failed to parse Glyphs source {}: {e}",
            path.display()
        ))
    })
}

struct GlyphEntry {
    rank: usize,
    tiebreak_name: Option<String>,
    text: String,
}

/// Assembles an in-memory `.glyphs` ASCII plist from a `.glyphspackage` directory through
/// `files` (reading all `glyphs/*.glyph` files in parallel) so `glyphs_reader::Font` can parse
/// local and virtual-filesystem packages identically.
fn assemble_glyphspackage_plist(path: &Path, files: &dyn FileProvider) -> Result<String> {
    let fontinfo_path = path.join("fontinfo.plist");
    let fontinfo = files
        .read_to_string(&fontinfo_path)
        .map_err(|e| Error::io(&fontinfo_path, e))?;

    let order_plist = load_order_plist(path, files)?;
    let mut order_rank: HashMap<&str, usize> = HashMap::new();
    for (idx, name) in order_plist
        .as_ref()
        .and_then(Plist::as_array)
        .into_iter()
        .flatten()
        .filter_map(Plist::as_str)
        .enumerate()
    {
        order_rank.entry(name).or_insert(idx);
    }

    let entries = load_sorted_glyphs(path, files, &order_rank)?;
    splice_glyphs_into_fontinfo(&fontinfo, &fontinfo_path, &entries)
}

fn load_order_plist(path: &Path, files: &dyn FileProvider) -> Result<Option<Plist>> {
    let order_path = path.join("order.plist");
    if !files.is_file(&order_path) {
        return Ok(None);
    }
    let raw_order = files
        .read_to_string(&order_path)
        .map_err(|e| Error::io(&order_path, e))?;
    Plist::parse(&raw_order).map(Some).map_err(|e| {
        Error::Parse(format!(
            "Plist parse error in {}: {e}",
            order_path.display()
        ))
    })
}

fn load_sorted_glyphs(
    path: &Path,
    files: &dyn FileProvider,
    order_rank: &HashMap<&str, usize>,
) -> Result<Vec<GlyphEntry>> {
    let glyphs_dir = path.join("glyphs");
    if !files.is_dir(&glyphs_dir) {
        return Ok(Vec::new());
    }
    let glyph_files: Vec<PathBuf> = files
        .list_dir(&glyphs_dir)
        .map_err(|e| Error::io(&glyphs_dir, e))?
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "glyph"))
        .collect();

    let mut entries: Vec<GlyphEntry> = glyph_files
        .par_iter()
        .map(|file| {
            let text = files.read_to_string(file).map_err(|e| Error::io(file, e))?;
            let (rank, tiebreak_name) = {
                let name = extract_glyphname(&text).unwrap_or_else(|| {
                    Cow::Borrowed(file.file_stem().and_then(OsStr::to_str).unwrap_or_default())
                });
                match order_rank.get(name.as_ref()) {
                    Some(&rank) => (rank, None),
                    None => (usize::MAX, Some(name.into_owned())),
                }
            };
            Ok(GlyphEntry {
                rank,
                tiebreak_name,
                text,
            })
        })
        .collect::<Result<_>>()?;
    entries.sort_by(|a, b| {
        a.rank
            .cmp(&b.rank)
            .then_with(|| a.tiebreak_name.cmp(&b.tiebreak_name))
    });
    Ok(entries)
}

fn splice_glyphs_into_fontinfo(
    fontinfo: &str,
    fontinfo_path: &Path,
    entries: &[GlyphEntry],
) -> Result<String> {
    let (close_brace, last_sig) = find_top_level_close_brace(fontinfo).ok_or_else(|| {
        Error::Parse(format!(
            "Missing closing '}}' in {}",
            fontinfo_path.display()
        ))
    })?;
    let total_glyph_bytes: usize = entries.iter().map(|e| e.text.trim().len() + 2).sum();
    let prefix = fontinfo[..close_brace].trim_end();
    let suffix = &fontinfo[close_brace..];
    let mut out = String::with_capacity(prefix.len() + suffix.len() + total_glyph_bytes + 20);
    out.push_str(prefix);
    if !matches!(last_sig, Some((_, b';' | b'{'))) {
        if last_sig.is_none_or(|(pos, _)| pos + 1 != prefix.len()) {
            out.push('\n');
        }
        out.push(';');
    }
    out.push_str("\nglyphs = (\n");
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            out.push_str(",\n");
        }
        out.push_str(entry.text.trim());
    }
    out.push_str("\n);\n");
    out.push_str(suffix);
    Ok(out)
}

/// Finds the closing `}` of the top-level plist dictionary along with the byte offset and value of
/// the last significant (non-whitespace, non-comment) byte before it, ignoring braces inside
/// strings and comments.
fn find_top_level_close_brace(src: &str) -> Option<(usize, Option<(usize, u8)>)> {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    let mut last_sig = None;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
                last_sig = Some((i, b'"'));
            }
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
        }
        match b {
            b'"' => in_string = true,
            b'{' => {
                depth += 1;
                last_sig = Some((i, b'{'));
            }
            b'}' => {
                if depth == 1 {
                    return Some((i, last_sig));
                }
                depth = depth.saturating_sub(1);
                last_sig = Some((i, b'}'));
            }
            b if !b.is_ascii_whitespace() => last_sig = Some((i, b)),
            _ => {}
        }
        i += 1;
    }
    None
}

fn extract_glyphname(raw: &str) -> Option<Cow<'_, str>> {
    // Fast zero-copy path for standard multi-line `.glyph` files without escape sequences,
    // tracking top-level brace depth so nested dictionaries cannot shadow top-level `glyphname`.
    let mut depth = 0usize;
    let mut in_string = false;
    let mut fast = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if depth == 1
            && !in_string
            && let Some(val) = trimmed
                .strip_prefix("glyphname")
                .and_then(|s| s.trim_start().strip_prefix('='))
                .and_then(|s| s.trim().strip_suffix(';'))
                .map(str::trim)
        {
            let unquoted = val.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
            let matched = match unquoted {
                Some(s) if !s.contains('\\') && !s.contains('"') => Some(Cow::Borrowed(s)),
                None if !val.contains('"') && !val.contains('\\') && !val.is_empty() => {
                    Some(Cow::Borrowed(val))
                }
                _ => None,
            };
            if matched.is_some() {
                fast = matched;
                break;
            }
        }
        let bytes = trimmed.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if in_string => i += 1,
                b'"' => in_string = !in_string,
                b'/' if !in_string && bytes.get(i + 1) == Some(&b'/') => break,
                b'{' if !in_string => depth += 1,
                b'}' if !in_string => depth = depth.saturating_sub(1),
                _ => {}
            }
            i += 1;
        }
    }
    if fast.is_some() {
        return fast;
    }
    // Fallback to full plist parsing for single-line dicts, quoted keys, and escape sequences.
    Plist::parse(raw)
        .ok()
        .and_then(|plist| plist.get("glyphname")?.as_str().map(str::to_owned))
        .map(Cow::Owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fileio::StdFileProvider;

    #[test]
    fn test_extract_glyphname_variants() {
        let bare = extract_glyphname("{\nglyphname = home;\n}");
        assert_eq!(bare.as_deref(), Some("home"));
        assert!(matches!(bare, Some(Cow::Borrowed(_))));

        let quoted = extract_glyphname("{\nglyphname = \"foo.fill\";\n}");
        assert_eq!(quoted.as_deref(), Some("foo.fill"));
        assert!(matches!(quoted, Some(Cow::Borrowed(_))));

        let escaped = extract_glyphname("{\nglyphname = \"a\\\"b\\\\c\";\n}");
        assert_eq!(escaped.as_deref(), Some("a\"b\\c"));
        assert!(matches!(escaped, Some(Cow::Owned(_))));

        let single_line = extract_glyphname("{ glyphname = home; layers = (); }");
        assert_eq!(single_line.as_deref(), Some("home"));

        let quoted_key = extract_glyphname("{\n\"glyphname\" = home;\n}");
        assert_eq!(quoted_key.as_deref(), Some("home"));

        assert_eq!(
            extract_glyphname("{\nglyphname_extra = nope;\nlayers = ();\n}"),
            None
        );

        let nested =
            extract_glyphname("{\nuserData = {\nglyphname = shadow;\n};\nglyphname = real;\n}");
        assert_eq!(nested.as_deref(), Some("real"));
    }

    #[test]
    fn test_splice_comment_ending_in_same_byte_does_not_swallow_semicolon() {
        let plist = "{\nfamilyName = Demo // hello\n}\n";
        let spliced =
            splice_glyphs_into_fontinfo(plist, Path::new("fontinfo.plist"), &[]).expect("splice");
        assert!(
            spliced.contains("// hello\n;\nglyphs = ("),
            "semicolon swallowed by comment:\n{spliced}"
        );
    }

    #[test]
    fn test_assemble_glyphspackage_respects_order_and_tiebreak() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pkg = tmp.path().join("Demo.glyphspackage");
        let glyphs = pkg.join("glyphs");
        std::fs::create_dir_all(&glyphs).expect("mkdir");
        std::fs::write(
            pkg.join("fontinfo.plist"),
            "{\nfamilyName = Demo // trailing comment\n} // outer }\n",
        )
        .expect("fontinfo");
        std::fs::write(pkg.join("order.plist"), "(\nsecond,\nfirst,\nsecond\n)").expect("order");
        std::fs::write(glyphs.join("first.glyph"), "{\nglyphname = first;\n}").expect("g1");
        std::fs::write(glyphs.join("second.glyph"), "{\nglyphname = second;\n}").expect("g2");
        std::fs::write(glyphs.join("z_extra.glyph"), "{\nglyphname = z_extra;\n}").expect("g3");
        std::fs::write(glyphs.join("a_extra.glyph"), "{\nglyphname = a_extra;\n}").expect("g4");

        let plist = assemble_glyphspackage_plist(&pkg, &StdFileProvider).expect("assemble");
        let pos = |needle: &str| plist.find(needle).expect(needle);
        assert!(pos("glyphname = second;") < pos("glyphname = first;"));
        assert!(pos("glyphname = first;") < pos("glyphname = a_extra;"));
        assert!(pos("glyphname = a_extra;") < pos("glyphname = z_extra;"));
    }
}
