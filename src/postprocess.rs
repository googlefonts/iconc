//! Post-compilation OpenType table patching (`prep` injection and rename clones).

use crate::compiler::BuiltFont;
use crate::error::{Error, Result};
use crate::pipeline::CloneTargetSpec;
use font_types::{NameId, Tag};
use read_fonts::{FontRef, TableProvider};
use std::borrow::Cow;
use std::path::Path;
use write_fonts::FontBuilder;
use write_fonts::from_obj::ToOwnedTable;
use write_fonts::tables::name::{Name, NameRecord};

/// Non-hinting TrueType `prep` bytecode (`PUSHW_1 511, SCANCTRL, PUSHB_1 4, SCANTYPE`).
/// Matches `gftools.fix.fix_nonhinting_font`.
pub(crate) const NONHINTING_PREP_BYTES: [u8; 7] = [0xB8, 0x01, 0xFF, 0x85, 0xB0, 0x04, 0x8D];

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
    let base_family = base_name
        .name_record
        .iter()
        .filter(|r| r.name_id == NameId::FAMILY_NAME)
        .min_by_key(|r| match (r.platform_id, r.encoding_id, r.language_id) {
            (3, 1, 0x0409) => 0,
            (3, 10, 0x0409) => 1,
            (3, _, 0x0409) => 2,
            (3, _, _) => 3,
            (0, _, _) => 4,
            _ => 5,
        })
        .map(|r| r.string.as_str())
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
    let (first_old, first_new, second_old, second_new) = if is_postscript_name_id(rec.name_id) {
        (old_ps, new_ps, old_family, new_family)
    } else {
        (old_family, new_family, old_ps, new_ps)
    };
    let replace_one = |old: &str, new: &str| -> Option<String> {
        if old.is_empty() || old == new || !raw.contains(old) {
            return None;
        }
        Some(raw.replacen(old, new, 1))
    };
    let updated = if rec.name_id == NameId::UNIQUE_ID {
        rewrite_unique_id(raw, old_family, new_family, old_ps, new_ps)
    } else {
        replace_one(first_old, first_new)
            .or_else(|| replace_one(second_old, second_new))
            .or_else(|| {
                (is_pure_family_name_id(rec.name_id)
                    && raw != new_family
                    && !raw.contains(old_family))
                .then(|| new_family.to_owned())
            })
            .or_else(|| {
                (old_ps.is_empty()
                    && matches!(
                        rec.name_id,
                        NameId::POSTSCRIPT_NAME | NameId::VARIATIONS_POSTSCRIPT_NAME_PREFIX
                    )
                    && (raw.is_empty() || raw.starts_with('-')))
                .then(|| format!("{new_ps}{raw}"))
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

/// Rewrites `UNIQUE_ID` (typically `"version;vendor;Family-Style"`), preferring the trailing
/// `;`-delimited segment so a vendor ID matching `old_ps` is not replaced ahead of `old_family`.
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
                && best.is_none_or(|(best_pos, _, _)| pos > best_pos)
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
    if let Some((prefix, tail)) = raw.rsplit_once(';')
        && let Some(new_tail) = rreplace_best(tail)
    {
        return Some(format!("{prefix};{new_tail}"));
    }
    rreplace_best(raw)
}

/// Matches `fontir`'s `normalize_for_postscript(..., false)`: keeps printable ASCII `0x21..=0x7E`
/// excluding whitespace and PostScript delimiters `[](){}<>/%`.
fn normalize_for_postscript(s: &str) -> Cow<'_, str> {
    let is_valid = |c: char| c.is_ascii_graphic() && !"[](){}<>/%".contains(c);
    if s.chars().all(is_valid) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.chars().filter(|&c| is_valid(c)).collect())
    }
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
        NameId::POSTSCRIPT_NAME | NameId::UNIQUE_ID | NameId::VARIATIONS_POSTSCRIPT_NAME_PREFIX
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

fn rebuild_font(
    font: &FontRef<'_>,
    font_label: &Path,
    name_override: Option<&Name>,
    add_nonhinting_prep: bool,
) -> Result<Vec<u8>> {
    let mut builder = FontBuilder::new();
    if let Some(name_table) = name_override {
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

        // UNIQUE_ID prefers trailing segment over vendor ID matching old_ps.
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
}
