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
    let close_brace = find_top_level_close_brace(fontinfo).ok_or_else(|| {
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
    if !matches!(prefix.as_bytes().last(), Some(b';' | b'{')) {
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

/// Finds the byte offset of the closing `}` of the top-level plist dictionary, ignoring braces
/// inside double-quoted strings.
///
/// Matches `glyphs-reader`'s ASCII plist lexer, which has no comment syntax (`//` and `/*` are
/// not comments; `/` is valid in unquoted atoms such as URLs).
fn find_top_level_close_brace(src: &str) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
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
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                if depth == 1 {
                    return Some(i);
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Matches `glyphs-reader`'s `is_alnum` character class for unquoted ASCII plist atoms.
fn is_plist_atom_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'/' | b':' | b'.' | b'-')
}

fn extract_glyphname(raw: &str) -> Option<Cow<'_, str>> {
    // Fast zero-copy path for standard single-statement multi-line `.glyph` files without escape
    // sequences, tracking top-level brace depth so nested dictionaries cannot shadow top-level
    // `glyphname`.
    let mut depth = 0usize;
    let mut in_string = false;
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
            let matched = match val.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                Some(s) if !s.contains(['\\', '"']) => Some(Cow::Borrowed(s)),
                None if !val.is_empty() && val.bytes().all(is_plist_atom_byte) => {
                    Some(Cow::Borrowed(val))
                }
                _ => None,
            };
            if matched.is_some() {
                return matched;
            }
            break;
        }
        let bytes = trimmed.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if in_string => i += 1,
                b'"' => in_string = !in_string,
                b'{' if !in_string => depth += 1,
                b'}' if !in_string => depth = depth.saturating_sub(1),
                _ => {}
            }
            i += 1;
        }
    }
    // Fallback to full plist parsing for single-line dicts, multi-statement lines, quoted keys,
    // and escape sequences.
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

        let multi_stmt = extract_glyphname("{\nglyphname = home; note = foo;\n}");
        assert_eq!(multi_stmt.as_deref(), Some("home"));

        let multi_stmt_quoted = extract_glyphname("{\nglyphname = \"home\"; note = \"foo\";\n}");
        assert_eq!(multi_stmt_quoted.as_deref(), Some("home"));

        let multi_stmt_override = extract_glyphname("{\nglyphname = first; glyphname = second;\n}");
        assert_eq!(multi_stmt_override.as_deref(), Some("second"));

        let quoted_semicolon = extract_glyphname("{\nglyphname = \"a;b\";\n}");
        assert_eq!(quoted_semicolon.as_deref(), Some("a;b"));
        assert!(matches!(quoted_semicolon, Some(Cow::Borrowed(_))));

        let unquoted_url_before_nested = extract_glyphname(
            "{\nurl = https://example.com; userData = {\nglyphname = shadow;\n};\nglyphname = real;\n}",
        );
        assert_eq!(unquoted_url_before_nested.as_deref(), Some("real"));
    }

    #[test]
    fn test_splice_unquoted_url_and_no_comment_skipping() {
        let entries = [GlyphEntry {
            rank: 0,
            tiebreak_name: None,
            text: "{\nglyphname = home;\nlayers = ({ layerId = m01; width = 1000; });\n}\n"
                .to_owned(),
        }];
        let newline_close = "{\n.formatVersion = 3;\nfamilyName = Demo;\nfontMaster = ({ id = m01; });\nunitsPerEm = 1000;\ndesignerURL = https://example.com;\n}\n";
        let same_line_close = "{ .formatVersion = 3; familyName = Demo; fontMaster = ({ id = m01; }); unitsPerEm = 1000; designerURL = https://example.com; }";
        for plist in [newline_close, same_line_close] {
            let spliced = splice_glyphs_into_fontinfo(plist, Path::new("fontinfo.plist"), &entries)
                .expect("splice");
            let font = Font::load_from_string(&spliced).expect("valid glyphs font");
            assert_eq!(
                font.all_names.get("designerURL").map(Vec::as_slice),
                Some([("dflt".to_owned(), "https://example.com".to_owned())].as_slice()),
            );
            assert_eq!(font.glyph_order.len(), 1);
            assert_eq!(font.glyph_order[0].as_str(), "home");
        }

        // `//` and `/*` are not comments in `glyphs-reader`'s lexer.
        let with_slashes = "{\n.formatVersion = 3;\nfamilyName = Demo // hello\n}\n";
        let spliced_slashes =
            splice_glyphs_into_fontinfo(with_slashes, Path::new("fontinfo.plist"), &[])
                .expect("splice");
        assert!(Font::load_from_string(&spliced_slashes).is_err());

        assert_eq!(find_top_level_close_brace("{ /* }"), Some(5));
        assert_eq!(find_top_level_close_brace("{ /* }\n*/ }"), Some(5));
    }

    #[test]
    fn test_assemble_glyphspackage_respects_order_and_tiebreak() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pkg = tmp.path().join("Demo.glyphspackage");
        let glyphs = pkg.join("glyphs");
        std::fs::create_dir_all(&glyphs).expect("mkdir");
        std::fs::write(
            pkg.join("fontinfo.plist"),
            "{\n.formatVersion = 3;\nfamilyName = Demo;\nfontMaster = ({ id = m01; });\nunitsPerEm = 1000;\ndesignerURL = https://example.com;\n}\n",
        )
        .expect("fontinfo");
        std::fs::write(pkg.join("order.plist"), "(\nsecond,\nfirst,\nsecond\n)").expect("order");
        let glyph = |name: &str| {
            format!("{{\nglyphname = {name};\nlayers = ({{ layerId = m01; width = 1000; }});\n}}")
        };
        std::fs::write(glyphs.join("first.glyph"), glyph("first")).expect("g1");
        std::fs::write(glyphs.join("second.glyph"), glyph("second")).expect("g2");
        std::fs::write(glyphs.join("z_extra.glyph"), glyph("z_extra")).expect("g3");
        std::fs::write(glyphs.join("a_extra.glyph"), glyph("a_extra")).expect("g4");

        let plist = assemble_glyphspackage_plist(&pkg, &StdFileProvider).expect("assemble");
        let font = Font::load_from_string(&plist).expect("valid glyphs font");
        let order: Vec<&str> = font.glyph_order.iter().map(|s| s.as_str()).collect();
        assert_eq!(order, ["second", "first", "a_extra", "z_extra"]);
    }
}
