//! Post-compilation OpenType table patching (`prep` injection and rename clones).

use crate::compiler::BuiltFont;
use crate::error::{Error, Result};
use crate::pipeline::CloneTargetSpec;
use font_types::{NameId, Tag};
use read_fonts::tables::cmap::PlatformId;
use read_fonts::tables::glyf::bytecode::Opcode;
use read_fonts::tables::name::{Encoding, MacRomanMapping};
use read_fonts::{FontRef, TableProvider};
use std::cmp::Reverse;
use std::path::Path;
use write_fonts::FontBuilder;
use write_fonts::from_obj::ToOwnedTable;
use write_fonts::tables::name::{Name, NameRecord};

// OpenType `name` table Windows encoding & language IDs (not yet typed enums in `read-fonts`).
const WINDOWS_ENCODING_UNICODE_BMP: u16 = 1;
const WINDOWS_ENCODING_UNICODE_FULL: u16 = 10;
const WINDOWS_LANG_ENGLISH_US: u16 = 0x0409;

// `SCANCTRL` operand: bit 8 (always enable dropout control below threshold) + threshold 255 = 511.
const SCANCTRL_DROPOUT_ALL_SIZES: [u8; 2] = 0x01FF_u16.to_be_bytes();
// `SCANTYPE` operand: smart dropout control, excluding stubs.
const SCANTYPE_SMART_NO_STUBS: u8 = 4;

/// Non-hinting TrueType `prep` bytecode (`PUSHW_1 511, SCANCTRL, PUSHB_1 4, SCANTYPE`).
/// Matches `gftools.fix.fix_nonhinting_font`.
const NONHINTING_PREP_BYTES: [u8; 7] = [
    Opcode::PUSHW000 as u8,
    SCANCTRL_DROPOUT_ALL_SIZES[0],
    SCANCTRL_DROPOUT_ALL_SIZES[1],
    Opcode::SCANCTRL as u8,
    Opcode::PUSHB000 as u8,
    SCANTYPE_SMART_NO_STUBS,
    Opcode::SCANTYPE as u8,
];

/// Selection order when locating the canonical family name record for `clone_of` rewriting.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum NameRecordPriority {
    WindowsUnicodeBmpEnUs,
    WindowsUnicodeFullEnUs,
    WindowsEnUs,
    WindowsAny,
    UnicodeAny,
    Other,
}

fn name_record_priority(record: &NameRecord) -> NameRecordPriority {
    match (
        PlatformId::new(record.platform_id),
        record.encoding_id,
        record.language_id,
    ) {
        (PlatformId::Windows, WINDOWS_ENCODING_UNICODE_BMP, WINDOWS_LANG_ENGLISH_US) => {
            NameRecordPriority::WindowsUnicodeBmpEnUs
        }
        (PlatformId::Windows, WINDOWS_ENCODING_UNICODE_FULL, WINDOWS_LANG_ENGLISH_US) => {
            NameRecordPriority::WindowsUnicodeFullEnUs
        }
        (PlatformId::Windows, _, WINDOWS_LANG_ENGLISH_US) => NameRecordPriority::WindowsEnUs,
        (PlatformId::Windows, _, _) => NameRecordPriority::WindowsAny,
        (PlatformId::Unicode, _, _) => NameRecordPriority::UnicodeAny,
        _ => NameRecordPriority::Other,
    }
}

/// Finalizes a compiled `.ttf` and any requested first-class rename clones in a single parse pass,
/// injecting `NONHINTING_PREP_BYTES` when `add_nonhinting_prep` is `true`.
///
/// When `emit_base` is `false`, only `clones` are returned (allowing callers to select a clone
/// target without emitting its compiled base).
pub(crate) fn finalize_font_and_clones(
    raw_bytes: &[u8],
    label: &str,
    output_path: &Path,
    emit_base: bool,
    add_nonhinting_prep: bool,
    clones: &[CloneTargetSpec],
) -> Result<Vec<BuiltFont>> {
    if !add_nonhinting_prep && clones.is_empty() {
        return Ok(emit_base
            .then(|| BuiltFont {
                label: label.to_owned(),
                output_path: output_path.to_path_buf(),
                bytes: raw_bytes.to_vec(),
            })
            .into_iter()
            .collect());
    }

    let font =
        FontRef::new(raw_bytes).map_err(|e| Error::font_table(output_path, e.to_string()))?;

    let mut out = if clones.is_empty() {
        Vec::with_capacity(usize::from(emit_base))
    } else {
        build_clone_fonts(&font, output_path, clones, add_nonhinting_prep)?
    };
    if emit_base {
        out.push(build_base_font(
            &font,
            raw_bytes,
            label,
            output_path,
            add_nonhinting_prep,
        )?);
    }
    Ok(out)
}

fn build_clone_fonts(
    font: &FontRef<'_>,
    base_output_path: &Path,
    clones: &[CloneTargetSpec],
    add_nonhinting_prep: bool,
) -> Result<Vec<BuiltFont>> {
    let base_name: Name = font
        .name()
        .map_err(|e| {
            Error::font_table(
                base_output_path,
                format!("Font missing valid name table: {e}"),
            )
        })?
        .to_owned_table();
    let pick_name = |id: NameId| {
        base_name
            .name_record
            .iter()
            .filter(|r| r.name_id == id)
            .min_by_key(|r| name_record_priority(r))
            .map(|r| r.string.as_str())
    };
    // Prefer unlinked ID 16 over style-linked ID 1 so non-RIBBI defaults (e.g. ID 1 = "My Icons
    // Thin", ID 16 = "My Icons", ID 6 = "MyIcons-Thin") rewrite IDs 1, 3, 4, 6, 16, and 25 cleanly.
    let base_family = pick_name(NameId::TYPOGRAPHIC_FAMILY_NAME)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| pick_name(NameId::FAMILY_NAME))
        .ok_or_else(|| {
            Error::font_table(
                base_output_path,
                "Font missing FAMILY_NAME record for clone_of",
            )
        })?;
    if base_family.trim().is_empty() {
        return Err(Error::font_table(
            base_output_path,
            "Font has empty FAMILY_NAME record for clone_of",
        ));
    }
    let base_ps = normalize_for_postscript(base_family);

    clones
        .iter()
        .map(|clone| {
            let new_ps = normalize_for_postscript(&clone.family_name);
            if new_ps.is_empty() {
                return Err(Error::InvalidConfig(format!(
                    "clone_of target '{}' family_name '{}' must contain at least one valid \
                     PostScript name character",
                    clone.label, clone.family_name
                )));
            }
            let cloned_name = rewrite_family_names(
                &base_name,
                base_family,
                &base_ps,
                &clone.family_name,
                &new_ps,
            );
            let bytes = rebuild_font(
                font,
                &clone.output_path,
                Some(&cloned_name),
                add_nonhinting_prep,
            )?;
            Ok(BuiltFont {
                label: clone.label.clone(),
                output_path: clone.output_path.clone(),
                bytes,
            })
        })
        .collect()
}

fn build_base_font(
    font: &FontRef<'_>,
    raw_bytes: &[u8],
    label: &str,
    output_path: &Path,
    add_nonhinting_prep: bool,
) -> Result<BuiltFont> {
    let bytes = if add_nonhinting_prep {
        rebuild_font(font, output_path, None, true)?
    } else {
        raw_bytes.to_vec()
    };
    Ok(BuiltFont {
        label: label.to_owned(),
        output_path: output_path.to_path_buf(),
        bytes,
    })
}

fn rewrite_family_names(
    base_name: &Name,
    old_family: &str,
    old_ps: &str,
    new_family: &str,
    new_ps: &str,
) -> Name {
    let name_record = base_name
        .name_record
        .iter()
        .map(|rec| rewrite_name_record(rec, old_family, new_family, old_ps, new_ps))
        .collect();
    Name {
        name_record,
        lang_tag_record: base_name.lang_tag_record.clone(),
    }
}

fn rewrite_name_record(
    rec: &NameRecord,
    old_family: &str,
    new_family: &str,
    old_ps: &str,
    new_ps: &str,
) -> NameRecord {
    if !is_family_derived_name_id(rec.name_id) {
        return rec.clone();
    }
    let raw = rec.string.as_str();
    let replace_one = |old: &str, new: &str| -> Option<String> {
        if old.is_empty() || old == new || !raw.contains(old) {
            return None;
        }
        Some(raw.replacen(old, new, 1))
    };
    let updated = if rec.name_id == NameId::UNIQUE_ID {
        rewrite_unique_id(raw, old_family, new_family, old_ps, new_ps)
    } else if is_postscript_name_id(rec.name_id) {
        [old_ps, old_family]
            .into_iter()
            .filter(|&old| !old.is_empty() && old != new_ps)
            .filter_map(|old| raw.find(old).map(|pos| (pos, old)))
            .min_by_key(|&(pos, old)| (pos, Reverse(old.len())))
            .map(|(pos, old)| format!("{}{new_ps}{}", &raw[..pos], &raw[pos + old.len()..]))
            .or_else(|| prefix_empty_postscript_family(raw, old_ps, new_ps))
    } else {
        replace_one(old_family, new_family)
            .or_else(|| replace_one(old_ps, new_ps))
            .or_else(|| {
                (is_pure_family_name_id(rec.name_id)
                    && raw != new_family
                    && !raw.contains(old_family))
                .then(|| new_family.to_owned())
            })
    };
    match updated {
        Some(string) => NameRecord::new(
            rec.platform_id,
            rec.encoding_id,
            rec.language_id,
            rec.name_id,
            string.into(),
        ),
        None => rec.clone(),
    }
}

/// Rewrites `UNIQUE_ID` (typically `"version;vendor;Family-Style"`).
///
/// When `;` is present, restricts replacement to the trailing `;`-delimited segment so a vendor
/// ID or version prefix matching the old family name is never overwritten.
fn rewrite_unique_id(
    raw: &str,
    old_family: &str,
    new_family: &str,
    old_ps: &str,
    new_ps: &str,
) -> Option<String> {
    let rreplace_best = |segment: &str| -> Option<String> {
        let mut best: Option<(usize, &str, &str)> = None;
        for (old, new) in [(old_ps, new_ps), (old_family, new_family)] {
            if !old.is_empty()
                && old != new
                && let Some(pos) = segment.rfind(old)
                && best.is_none_or(|(best_pos, best_old, _)| {
                    (pos + old.len(), old.len()) > (best_pos + best_old.len(), best_old.len())
                })
            {
                best = Some((pos, old, new));
            }
        }
        let (pos, old, new) = best?;
        Some(format!(
            "{}{}{}",
            &segment[..pos],
            new,
            &segment[pos + old.len()..]
        ))
    };
    let rewrite_segment = |segment: &str| -> Option<String> {
        rreplace_best(segment).or_else(|| prefix_empty_postscript_family(segment, old_ps, new_ps))
    };
    if let Some((prefix, tail)) = raw.rsplit_once(';') {
        rewrite_segment(tail).map(|new_tail| format!("{prefix};{new_tail}"))
    } else {
        rewrite_segment(raw)
    }
}

fn prefix_empty_postscript_family(raw: &str, old_ps: &str, new_ps: &str) -> Option<String> {
    (old_ps.is_empty() && (raw.is_empty() || raw.starts_with('-')))
        .then(|| format!("{new_ps}{raw}"))
}

/// Delegates to [`fontir::ir::normalize_for_postscript`] (`allow_spaces = false`): keeps
/// printable ASCII `0x21..=0x7E` excluding whitespace and PostScript delimiters `[](){}<>/%`.
pub(crate) fn normalize_for_postscript(s: &str) -> String {
    let mut out = s.to_owned();
    fontir::ir::normalize_for_postscript(&mut out, false);
    out
}

fn is_pure_family_name_id(id: NameId) -> bool {
    matches!(
        id,
        NameId::FAMILY_NAME | NameId::TYPOGRAPHIC_FAMILY_NAME | NameId::WWS_FAMILY_NAME
    )
}

fn is_postscript_name_id(id: NameId) -> bool {
    matches!(
        id,
        NameId::POSTSCRIPT_NAME | NameId::VARIATIONS_POSTSCRIPT_NAME_PREFIX
    )
}

pub(crate) fn is_family_derived_name_id(id: NameId) -> bool {
    matches!(
        id,
        NameId::FAMILY_NAME
            | NameId::UNIQUE_ID
            | NameId::FULL_NAME
            | NameId::POSTSCRIPT_NAME
            | NameId::TYPOGRAPHIC_FAMILY_NAME
            | NameId::WWS_FAMILY_NAME
            | NameId::VARIATIONS_POSTSCRIPT_NAME_PREFIX
    )
}

/// Validates every `NameRecord`'s encoding and `u16` encoded byte length before serialization.
///
/// `write-fonts` checks `Name` record ordering and uniqueness in `Validate for Name` without
/// invoking `NameRecord::validate` or checking encoded string lengths, so unencodable characters,
/// unsupported `(platform_id, encoding_id)` pairs, or strings exceeding `u16::MAX` encoded bytes
/// would otherwise panic (or silently wrap `NameRecord.length` modulo 65,536 in release builds for
/// UTF-16BE) inside `NameStringWriter`.
fn validate_name_record_encodings(name_table: &Name, font_label: &Path) -> Result<()> {
    let max_bytes = usize::from(u16::MAX);
    let err = |r: &NameRecord, msg: String| {
        Error::font_table(
            font_label,
            format!(
                "{msg} ({}, platform={}, encoding={}, language={})",
                r.name_id, r.platform_id, r.encoding_id, r.language_id
            ),
        )
    };
    for record in &name_table.name_record {
        let s = record.string.as_str();
        let encoded_len = match Encoding::new(record.platform_id, record.encoding_id) {
            Encoding::Utf16Be => s.encode_utf16().count().saturating_mul(2),
            Encoding::MacRoman => {
                if let Some(ch) = s.chars().find(|&c| MacRomanMapping.encode(c).is_none()) {
                    return Err(err(
                        record,
                        format!(
                            "Cannot encode name record as MacRoman: unsupported character {ch:?} ({})",
                            ch.escape_unicode()
                        ),
                    ));
                }
                s.chars().count()
            }
            Encoding::Unknown => {
                return Err(err(record, "Unsupported name record encoding".into()));
            }
        };
        if encoded_len > max_bytes {
            return Err(err(
                record,
                format!(
                    "Name record encoded length {encoded_len} bytes exceeds maximum {max_bytes} bytes"
                ),
            ));
        }
    }
    Ok(())
}

fn rebuild_font(
    font: &FontRef<'_>,
    font_label: &Path,
    name_override: Option<&Name>,
    add_nonhinting_prep: bool,
) -> Result<Vec<u8>> {
    let mut builder = FontBuilder::new();
    if let Some(name_table) = name_override {
        validate_name_record_encodings(name_table, font_label)?;
        builder.add_table(name_table).map_err(|e| {
            Error::font_table(font_label, format!("Failed to serialize name table: {e}"))
        })?;
    }
    if add_nonhinting_prep {
        builder.add_raw(Tag::new(b"prep"), NONHINTING_PREP_BYTES.as_slice());
    }

    // Copy remaining tables directly instead of `FontBuilder::copy_missing_tables` so we preserve
    // precomputed checksums (avoiding re-hashing large `glyf`/`gvar` tables) and return an error on
    // missing table bytes.
    for record in font.table_directory().table_records() {
        let tag = record.tag();
        if builder.contains(tag) {
            continue;
        }
        let table_data = font.data_for_tag(tag).ok_or_else(|| {
            Error::font_table(font_label, format!("Missing table bytes for '{tag}'"))
        })?;
        builder.add_raw_with_checksum(tag, table_data.as_bytes(), record.checksum());
    }

    Ok(builder.build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn minimal_ttf(family: &str, version: &str) -> Vec<u8> {
        let ps = format!("{}-Regular", family.replace(' ', ""));
        let mut records = vec![
            NameRecord::new(
                3,
                1,
                0x409,
                NameId::COPYRIGHT_NOTICE,
                "Copyright My Icons".to_owned().into(),
            ),
            NameRecord::new(3, 1, 0x409, NameId::FAMILY_NAME, family.to_owned().into()),
            NameRecord::new(
                3,
                1,
                0x409,
                NameId::UNIQUE_ID,
                format!("1.000;TEST;{ps}").into(),
            ),
            NameRecord::new(
                3,
                1,
                0x409,
                NameId::FULL_NAME,
                format!("{family} Regular").into(),
            ),
            NameRecord::new(
                3,
                1,
                0x409,
                NameId::VERSION_STRING,
                version.to_owned().into(),
            ),
            NameRecord::new(3, 1, 0x409, NameId::POSTSCRIPT_NAME, ps.into()),
        ];
        records.sort();
        let name = Name::new(records);
        let mut builder = FontBuilder::new();
        builder.add_table(&name).expect("add name");
        builder.add_raw(Tag::new(b"head"), [0u8; 54].as_slice());
        builder.build()
    }

    fn read_name_string(ttf_bytes: &[u8], id: NameId) -> String {
        let font = FontRef::new(ttf_bytes).expect("parse ttf");
        let name = font.name().expect("name table");
        name.name_record()
            .iter()
            .find(|r| r.name_id() == id)
            .expect("name record")
            .string(name.string_data())
            .expect("decode name")
            .to_string()
    }

    #[test]
    fn test_finalize_font_and_clones_family_rewrite_and_emit_base() {
        let raw = minimal_ttf("My Icons", "Version 1.000;fontc 2.0.1");
        let clones = vec![CloneTargetSpec {
            label: "alt-icons".into(),
            output_path: PathBuf::from("out/AltIcons[wght].ttf"),
            family_name: "Alt Icons".into(),
        }];

        let built = finalize_font_and_clones(
            &raw,
            "my-icons",
            Path::new("out/MyIcons[wght].ttf"),
            true,
            true,
            &clones,
        )
        .expect("finalize");
        assert_eq!(built.len(), 2);

        let clone_font = built
            .iter()
            .find(|f| f.output_path == Path::new("out/AltIcons[wght].ttf"))
            .unwrap();
        let base_font = built
            .iter()
            .find(|f| f.output_path == Path::new("out/MyIcons[wght].ttf"))
            .unwrap();

        assert_eq!(
            read_name_string(&base_font.bytes, NameId::FAMILY_NAME),
            "My Icons"
        );
        assert_eq!(
            read_name_string(&clone_font.bytes, NameId::FAMILY_NAME),
            "Alt Icons"
        );
        assert_eq!(
            read_name_string(&clone_font.bytes, NameId::FULL_NAME),
            "Alt Icons Regular"
        );
        assert_eq!(
            read_name_string(&clone_font.bytes, NameId::POSTSCRIPT_NAME),
            "AltIcons-Regular"
        );
        assert_eq!(
            read_name_string(&clone_font.bytes, NameId::UNIQUE_ID),
            "1.000;TEST;AltIcons-Regular"
        );
        // Copyright must NOT be blindly rewritten even if it contains the old family string.
        assert_eq!(
            read_name_string(&clone_font.bytes, NameId::COPYRIGHT_NOTICE),
            "Copyright My Icons"
        );
        assert_eq!(
            FontRef::new(&clone_font.bytes)
                .unwrap()
                .data_for_tag(Tag::new(b"prep"))
                .unwrap()
                .as_bytes(),
            &NONHINTING_PREP_BYTES
        );

        // Selecting clone only (`emit_base = false`) omits base font.
        let clone_only = finalize_font_and_clones(
            &raw,
            "my-icons",
            Path::new("out/MyIcons[wght].ttf"),
            false,
            true,
            &clones,
        )
        .expect("clone only");
        assert_eq!(clone_only.len(), 1);
        assert_eq!(clone_only[0].label, "alt-icons");
    }

    #[test]
    fn test_rewrite_family_names_does_not_double_replace_overlapping_names() {
        let raw = minimal_ttf("Icons", "Version 1.000");
        let clones = vec![CloneTargetSpec {
            label: "my-icons".into(),
            output_path: PathBuf::from("out/MyIcons[wght].ttf"),
            family_name: "My Icons".into(),
        }];

        let built = finalize_font_and_clones(
            &raw,
            "icons",
            Path::new("out/Icons[wght].ttf"),
            false,
            false,
            &clones,
        )
        .expect("finalize");
        assert_eq!(built.len(), 1);
        assert_eq!(
            read_name_string(&built[0].bytes, NameId::FAMILY_NAME),
            "My Icons"
        );
        assert_eq!(
            read_name_string(&built[0].bytes, NameId::FULL_NAME),
            "My Icons Regular"
        );
        assert_eq!(
            read_name_string(&built[0].bytes, NameId::POSTSCRIPT_NAME),
            "MyIcons-Regular"
        );
        assert_eq!(
            read_name_string(&built[0].bytes, NameId::UNIQUE_ID),
            "1.000;TEST;MyIcons-Regular"
        );
    }

    #[test]
    fn test_rewrite_edge_cases_unique_id_empty_and_postscript_sanitization() {
        // Empty FAMILY_NAME is rejected.
        let empty = minimal_ttf("", "Version 1.000");
        let clone = vec![CloneTargetSpec {
            label: "c".into(),
            output_path: PathBuf::from("C.ttf"),
            family_name: "New (Icons)".into(),
        }];
        assert!(
            finalize_font_and_clones(&empty, "b", Path::new("B.ttf"), false, false, &clone)
                .is_err()
        );

        // UNIQUE_ID replaces the last occurrence (preserving vendor ID matching family name),
        // and PostScript names strip whitespace and delimiters.
        let mut records = vec![
            NameRecord::new(3, 1, 0x409, NameId::FAMILY_NAME, "ACME".to_owned().into()),
            NameRecord::new(
                3,
                1,
                0x409,
                NameId::UNIQUE_ID,
                "1.000;ACME;ACME-Regular".to_owned().into(),
            ),
            NameRecord::new(
                3,
                1,
                0x409,
                NameId::POSTSCRIPT_NAME,
                "ACME-Regular".to_owned().into(),
            ),
            NameRecord::new(
                3,
                1,
                0x409,
                NameId::WWS_FAMILY_NAME,
                "Custom WWS".to_owned().into(),
            ),
        ];
        records.sort();
        let mut builder = FontBuilder::new();
        builder.add_table(&Name::new(records)).unwrap();
        builder.add_raw(Tag::new(b"head"), [0u8; 54].as_slice());
        let raw = builder.build();
        let built =
            finalize_font_and_clones(&raw, "b", Path::new("B.ttf"), false, false, &clone).unwrap();
        assert_eq!(
            read_name_string(&built[0].bytes, NameId::UNIQUE_ID),
            "1.000;ACME;NewIcons-Regular"
        );
        assert_eq!(
            read_name_string(&built[0].bytes, NameId::POSTSCRIPT_NAME),
            "NewIcons-Regular"
        );
        assert_eq!(
            read_name_string(&built[0].bytes, NameId::WWS_FAMILY_NAME),
            "New (Icons)"
        );

        // UNIQUE_ID restricts replacement to the trailing `;` segment (never clobbering vendor ID
        // or version prefix when the trailing segment does not match).
        assert_eq!(
            rewrite_unique_id(
                "1.000;ACMECorp;ACME Corp Regular",
                "ACME Corp",
                "New Corp",
                "ACMECorp",
                "NewCorp",
            )
            .as_deref(),
            Some("1.000;ACMECorp;New Corp Regular")
        );
        assert_eq!(
            rewrite_unique_id("1.000;ACME;Custom-Regular", "ACME", "New", "ACME", "New"),
            None
        );
        assert_eq!(
            rewrite_unique_id("1.000;TEST;Custom-Regular", "1.000", "New", "1.000", "New"),
            None
        );
        assert_eq!(
            rewrite_unique_id(
                "1.000;Icons ();Icons-Regular",
                "Icons ()",
                "Icons",
                "Icons",
                "Icons",
            ),
            None
        );

        // UNIQUE_ID picks the rightmost end offset, breaking same end-offset ties in favor of the
        // longer match (`old_family` over a shorter `old_ps`).
        assert_eq!(
            rewrite_unique_id(
                "1.000;TEST;Icons () Regular",
                "Icons ()",
                "New",
                "Icons",
                "New",
            )
            .as_deref(),
            Some("1.000;TEST;New Regular")
        );
        assert_eq!(
            rewrite_unique_id(
                "1.000;TEST;Icons 日本語 Regular",
                "Icons 日本語",
                "Alt Icons",
                "Icons",
                "AltIcons",
            )
            .as_deref(),
            Some("1.000;TEST;Alt Icons Regular")
        );

        // UNIQUE_ID handles empty `old_ps` consistently with IDs 6 and 25.
        assert_eq!(
            rewrite_unique_id("1.000;TEST;-Regular", "日本語", "New Icons", "", "NewIcons")
                .as_deref(),
            Some("1.000;TEST;NewIcons-Regular")
        );
        assert_eq!(
            rewrite_unique_id("1.000;TEST;", "日本語", "New Icons", "", "NewIcons").as_deref(),
            Some("1.000;TEST;NewIcons")
        );
        assert_eq!(
            rewrite_unique_id("-Regular", "日本語", "New Icons", "", "NewIcons").as_deref(),
            Some("NewIcons-Regular")
        );
        assert_eq!(
            rewrite_unique_id(
                "1.000;日本語;Custom-Regular",
                "日本語",
                "New Icons",
                "",
                "NewIcons",
            ),
            None
        );

        // PostScript IDs 6 and 25 always substitute sanitized `new_ps`, never raw `new_family`.
        for (id, input, expected) in [
            (
                NameId::POSTSCRIPT_NAME,
                "My Icons-Regular",
                "NewIcons-Regular",
            ),
            (
                NameId::VARIATIONS_POSTSCRIPT_NAME_PREFIX,
                "My Icons",
                "NewIcons",
            ),
        ] {
            let rec = NameRecord::new(3, 1, 0x409, id, input.to_owned().into());
            let rewritten =
                rewrite_name_record(&rec, "My Icons", "New (Icons)", "MyIcons", "NewIcons");
            assert_eq!(rewritten.string.as_str(), expected);
        }
        for (id, input) in [
            (NameId::POSTSCRIPT_NAME, "MyIcons-Regular"),
            (NameId::VARIATIONS_POSTSCRIPT_NAME_PREFIX, "MyIcons"),
        ] {
            let rec = NameRecord::new(3, 1, 0x409, id, input.to_owned().into());
            let rewritten = rewrite_name_record(&rec, "MyIcons", "My Icons", "MyIcons", "MyIcons");
            assert_eq!(rewritten.string.as_str(), input);
        }

        // Standard multi-word family rewrite preserves vendor prefix and updates PS/unique IDs.
        assert_eq!(
            rewrite_unique_id(
                "1.051;VEND;IconSet2-Regular",
                "Icon Set 2",
                "Alt Icons",
                "IconSet2",
                "AltIcons",
            )
            .as_deref(),
            Some("1.051;VEND;AltIcons-Regular")
        );

        // Rejects clone family_name with no valid PostScript characters.
        let bad_ps = vec![CloneTargetSpec {
            label: "c".into(),
            output_path: PathBuf::from("C.ttf"),
            family_name: "()".into(),
        }];
        assert!(
            finalize_font_and_clones(&raw, "b", Path::new("B.ttf"), false, false, &bad_ps).is_err()
        );
    }

    #[test]
    fn test_finalize_font_and_clones_validates_name_record_encodings() {
        let mut records = vec![
            NameRecord::new(1, 0, 0, NameId::FAMILY_NAME, "My Icons".to_owned().into()),
            NameRecord::new(
                3,
                1,
                0x409,
                NameId::FAMILY_NAME,
                "My Icons".to_owned().into(),
            ),
        ];
        records.sort();
        let mut builder = FontBuilder::new();
        builder.add_table(&Name::new(records)).expect("add name");
        builder.add_raw(Tag::new(b"head"), [0u8; 54].as_slice());
        let mac_roman_ttf = builder.build();

        // Valid MacRoman characters (including accented letters such as `é`) succeed.
        let valid_clone = vec![CloneTargetSpec {
            label: "alt-icons".into(),
            output_path: PathBuf::from("out/AltIcons.ttf"),
            family_name: "Alt Icons é".into(),
        }];
        let built = finalize_font_and_clones(
            &mac_roman_ttf,
            "my-icons",
            Path::new("out/MyIcons.ttf"),
            false,
            false,
            &valid_clone,
        )
        .expect("valid MacRoman clone should succeed");
        assert_eq!(built.len(), 1);
        let cloned_font = FontRef::new(&built[0].bytes).expect("parse cloned ttf");
        let cloned_name = cloned_font.name().expect("name table");
        let family_strings: Vec<String> = cloned_name
            .name_record()
            .iter()
            .filter(|r| r.name_id() == NameId::FAMILY_NAME)
            .map(|r| r.string(cloned_name.string_data()).unwrap().to_string())
            .collect();
        assert_eq!(family_strings, vec!["Alt Icons é", "Alt Icons é"]);

        // Non-MacRoman characters return `Err(Error::FontTable { .. })` instead of panicking.
        for bad_family in ["Alt Icons Ł", "Alt Icons 日本語"] {
            let clones = vec![CloneTargetSpec {
                label: "bad-clone".into(),
                output_path: PathBuf::from("out/Bad.ttf"),
                family_name: bad_family.into(),
            }];
            let err = finalize_font_and_clones(
                &mac_roman_ttf,
                "my-icons",
                Path::new("out/MyIcons.ttf"),
                false,
                false,
                &clones,
            )
            .expect_err("non-MacRoman clone should fail");
            assert!(
                matches!(err, Error::FontTable { .. }),
                "expected Error::FontTable for {bad_family:?}, got: {err}"
            );
            assert!(
                err.to_string().contains("MacRoman"),
                "expected MacRoman error for {bad_family:?}, got: {err}"
            );
        }

        // Unsupported `(platform_id, encoding_id)` pairs (`Encoding::Unknown`) are rejected rather
        // than panicking after a fallback rewrite.
        let mut unknown_records = vec![
            NameRecord::new(1, 1, 0, NameId::FAMILY_NAME, String::new().into()),
            NameRecord::new(
                3,
                1,
                0x409,
                NameId::FAMILY_NAME,
                "My Icons".to_owned().into(),
            ),
        ];
        unknown_records.sort();
        let mut unknown_builder = FontBuilder::new();
        unknown_builder
            .add_table(&Name::new(unknown_records))
            .expect("add name");
        unknown_builder.add_raw(Tag::new(b"head"), [0u8; 54].as_slice());
        let unknown_ttf = unknown_builder.build();
        let ascii_clone = vec![CloneTargetSpec {
            label: "alt-icons".into(),
            output_path: PathBuf::from("out/AltIcons.ttf"),
            family_name: "Alt Icons".into(),
        }];
        let err = finalize_font_and_clones(
            &unknown_ttf,
            "my-icons",
            Path::new("out/MyIcons.ttf"),
            false,
            false,
            &ascii_clone,
        )
        .expect_err("unknown name encoding should fail");
        assert!(
            matches!(err, Error::FontTable { .. }),
            "expected Error::FontTable, got: {err}"
        );
        assert!(
            err.to_string().contains("Unsupported name record encoding"),
            "got: {err}"
        );
    }

    #[test]
    fn test_rewrite_prefix_and_suffix_match_tiebreaks() {
        // UNIQUE_ID picks the rightmost end offset, breaking same end-offset ties in favor of the
        // longer match (`old_family` over a shorter `old_ps` prefix or suffix).
        assert_eq!(
            rewrite_unique_id(
                "1.000;TEST;() Icons Regular",
                "() Icons",
                "New",
                "Icons",
                "New",
            )
            .as_deref(),
            Some("1.000;TEST;New Regular")
        );
        assert_eq!(
            rewrite_unique_id(
                "1.000;TEST;Icons () Regular",
                "Icons ()",
                "New",
                "Icons",
                "New",
            )
            .as_deref(),
            Some("1.000;TEST;New Regular")
        );
        // Later disjoint matches still win over an earlier longer match.
        assert_eq!(
            rewrite_unique_id(
                "1.000;TEST;Icons () Icons",
                "Icons ()",
                "New",
                "Icons",
                "New",
            )
            .as_deref(),
            Some("1.000;TEST;Icons () New")
        );

        // PostScript IDs 6 and 25 pick the earliest match, breaking same-offset ties in favor of
        // the longer match, so both suffix- and prefix-stripped family names rewrite cleanly.
        for id in [
            NameId::POSTSCRIPT_NAME,
            NameId::VARIATIONS_POSTSCRIPT_NAME_PREFIX,
        ] {
            for (input, old_family) in [
                ("Icons ()-Regular", "Icons ()"),
                ("() Icons-Regular", "() Icons"),
            ] {
                let rec = NameRecord::new(3, 1, 0x409, id, input.to_owned().into());
                let rewritten =
                    rewrite_name_record(&rec, old_family, "New Icons", "Icons", "NewIcons");
                assert_eq!(
                    rewritten.string.as_str(),
                    "NewIcons-Regular",
                    "id={id}, input={input:?}"
                );
            }
        }
    }

    #[test]
    fn test_validate_name_record_encoded_byte_lengths() {
        let single_record_ttf = |platform: u16, encoding: u16, language: u16| {
            let name = Name::new(vec![NameRecord::new(
                platform,
                encoding,
                language,
                NameId::FAMILY_NAME,
                "My Icons".to_owned().into(),
            )]);
            let mut builder = FontBuilder::new();
            builder.add_table(&name).expect("add name");
            builder.add_raw(Tag::new(b"head"), [0u8; 54].as_slice());
            builder.build()
        };
        let label = Path::new("out/Clone.ttf");
        let family_id = NameId::FAMILY_NAME.to_string();

        // 32,767 ASCII chars = 65,534 UTF-16BE bytes (fits in u16).
        let ok_utf16 = "a".repeat(32_767);
        let utf16_ttf = single_record_ttf(3, 1, 0x409);
        assert!(
            validate_name_record_encodings(
                &Name::new(vec![NameRecord::new(
                    3,
                    1,
                    0x409,
                    NameId::FAMILY_NAME,
                    ok_utf16.clone().into(),
                )]),
                label,
            )
            .is_ok()
        );
        let built = finalize_font_and_clones(
            &utf16_ttf,
            "my-icons",
            Path::new("out/MyIcons.ttf"),
            false,
            false,
            &[CloneTargetSpec {
                label: "max-utf16".into(),
                output_path: label.to_path_buf(),
                family_name: ok_utf16.clone(),
            }],
        )
        .expect("32,767 ASCII UTF-16BE clone should succeed");
        assert_eq!(
            read_name_string(&built[0].bytes, NameId::FAMILY_NAME),
            ok_utf16
        );

        // 32,768 ASCII chars = 65,536 UTF-16BE bytes (exceeds u16::MAX).
        let err = finalize_font_and_clones(
            &utf16_ttf,
            "my-icons",
            Path::new("out/MyIcons.ttf"),
            false,
            false,
            &[CloneTargetSpec {
                label: "too-long-utf16".into(),
                output_path: label.to_path_buf(),
                family_name: "a".repeat(32_768),
            }],
        )
        .expect_err("32,768 ASCII UTF-16BE clone should fail");
        assert!(matches!(err, Error::FontTable { .. }), "got: {err}");
        let msg = err.to_string();
        assert!(msg.contains(&family_id), "got: {msg}");
        assert!(msg.contains("platform=3"), "got: {msg}");
        assert!(msg.contains("encoding=1"), "got: {msg}");
        assert!(msg.contains("language=1033"), "got: {msg}");
        assert!(msg.contains("65536"), "got: {msg}");

        // 16,384 non-BMP chars (32,768 UTF-16 code units) + 1 ASCII char = 65,538 bytes.
        let non_bmp = format!("{}a", "\u{1F600}".repeat(16_384));
        let err = finalize_font_and_clones(
            &utf16_ttf,
            "my-icons",
            Path::new("out/MyIcons.ttf"),
            false,
            false,
            &[CloneTargetSpec {
                label: "too-long-non-bmp".into(),
                output_path: label.to_path_buf(),
                family_name: non_bmp,
            }],
        )
        .expect_err("16,384 non-BMP + 1 ASCII UTF-16BE clone should fail");
        assert!(matches!(err, Error::FontTable { .. }), "got: {err}");
        assert!(err.to_string().contains("65538"), "got: {err}");

        // 65,535 ASCII chars fit in MacRoman; 65,536 ASCII chars exceed u16::MAX.
        assert!(
            validate_name_record_encodings(
                &Name::new(vec![NameRecord::new(
                    1,
                    0,
                    0,
                    NameId::FAMILY_NAME,
                    "a".repeat(65_535).into(),
                )]),
                label,
            )
            .is_ok()
        );
        let mac_ttf = single_record_ttf(1, 0, 0);
        let err = finalize_font_and_clones(
            &mac_ttf,
            "my-icons",
            Path::new("out/MyIcons.ttf"),
            false,
            false,
            &[CloneTargetSpec {
                label: "too-long-mac".into(),
                output_path: label.to_path_buf(),
                family_name: "a".repeat(65_536),
            }],
        )
        .expect_err("65,536 ASCII MacRoman clone should fail");
        assert!(matches!(err, Error::FontTable { .. }), "got: {err}");
        let msg = err.to_string();
        assert!(msg.contains(&family_id), "got: {msg}");
        assert!(msg.contains("platform=1"), "got: {msg}");
        assert!(msg.contains("encoding=0"), "got: {msg}");
        assert!(msg.contains("language=0"), "got: {msg}");
        assert!(msg.contains("65536"), "got: {msg}");
    }

    #[test]
    fn test_clone_of_prefers_typographic_family_name_for_non_ribbi_default() {
        let rec = |id, s: &str| NameRecord::new(3, 1, 0x0409, id, s.to_owned().into());
        let mut records = vec![
            rec(NameId::FAMILY_NAME, "My Icons Thin"),
            rec(NameId::SUBFAMILY_NAME, "Regular"),
            rec(NameId::UNIQUE_ID, "1.000;VEND;MyIcons-Thin"),
            rec(NameId::FULL_NAME, "My Icons Thin"),
            rec(NameId::POSTSCRIPT_NAME, "MyIcons-Thin"),
            rec(NameId::TYPOGRAPHIC_FAMILY_NAME, "My Icons"),
            rec(NameId::TYPOGRAPHIC_SUBFAMILY_NAME, "Thin"),
            rec(NameId::VARIATIONS_POSTSCRIPT_NAME_PREFIX, "MyIcons"),
        ];
        records.sort_by_key(|r| (r.platform_id, r.encoding_id, r.language_id, r.name_id));
        let mut builder = FontBuilder::new();
        builder.add_table(&Name::new(records)).unwrap();
        let bytes = builder.build();
        let built = finalize_font_and_clones(
            &bytes,
            "base",
            Path::new("out/Base.ttf"),
            false,
            false,
            &[CloneTargetSpec {
                label: "alt".into(),
                output_path: PathBuf::from("out/Alt.ttf"),
                family_name: "Alt Icons".into(),
            }],
        )
        .unwrap();
        let fref = FontRef::new(&built[0].bytes).unwrap();
        let name = fref.name().unwrap();
        let get = |id: NameId| {
            name.name_record()
                .iter()
                .find(|r| r.name_id() == id)
                .unwrap()
                .string(name.string_data())
                .unwrap()
                .to_string()
        };
        assert_eq!(get(NameId::FAMILY_NAME), "Alt Icons Thin");
        assert_eq!(get(NameId::UNIQUE_ID), "1.000;VEND;AltIcons-Thin");
        assert_eq!(get(NameId::FULL_NAME), "Alt Icons Thin");
        assert_eq!(get(NameId::POSTSCRIPT_NAME), "AltIcons-Thin");
        assert_eq!(get(NameId::TYPOGRAPHIC_FAMILY_NAME), "Alt Icons");
        assert_eq!(get(NameId::VARIATIONS_POSTSCRIPT_NAME_PREFIX), "AltIcons");
    }
}
