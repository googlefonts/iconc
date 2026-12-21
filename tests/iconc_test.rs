use iconc::{CompileOptions, Compiler, CurveMode, Error};
use read_fonts::types::{GlyphId, GlyphId16, NameId, Tag};
use read_fonts::{FontRef, TableProvider};
use std::path::{Path, PathBuf};

fn square_layer(id: &str, inset: f64) -> String {
    let far = 960.0 - inset;
    format!(
        "{{ layerId = \"{id}\"; shapes = ({{ closed = 1; nodes = (({inset},{inset},l),({far},{inset},l),({far},{far},l),({inset},{far},l)); }}); width = 960; }}"
    )
}

fn cubic_layer(id: &str, inset: f64) -> String {
    let far = 960.0 - inset;
    format!(
        "{{ layerId = \"{id}\"; shapes = ({{ closed = 1; nodes = (({inset},{inset},l),(480,{inset},o),({far},480,o),({far},{far},c),({inset},{far},l)); }}); width = 960; }}"
    )
}

fn glyph_entry(name: &str, unicode: Option<u32>, layers: &[String]) -> String {
    let uni = unicode
        .map(|u| format!("unicode = {u};"))
        .unwrap_or_default();
    format!(
        "{{ glyphname = \"{name}\"; layers = ({}); {uni} }}",
        layers.join(", ")
    )
}

fn write_minimal_glyphs_file(
    path: &Path,
    bold_ascender: i32,
    reverse_masters: bool,
    include_panose: bool,
) {
    let glyphs = [
        glyph_entry(
            ".notdef",
            None,
            &[square_layer("M_REG", 100.0), square_layer("M_BOLD", 80.0)],
        ),
        glyph_entry(
            "h",
            Some(b'h' as u32),
            &[square_layer("M_REG", 200.0), square_layer("M_BOLD", 180.0)],
        ),
        glyph_entry(
            "o",
            Some(b'o' as u32),
            &[square_layer("M_REG", 200.0), square_layer("M_BOLD", 180.0)],
        ),
        glyph_entry(
            "m",
            Some(b'm' as u32),
            &[square_layer("M_REG", 200.0), square_layer("M_BOLD", 180.0)],
        ),
        glyph_entry(
            "e",
            Some(b'e' as u32),
            &[square_layer("M_REG", 200.0), square_layer("M_BOLD", 180.0)],
        ),
        glyph_entry(
            "home",
            Some(0xE88A),
            &[cubic_layer("M_REG", 120.0), cubic_layer("M_BOLD", 80.0)],
        ),
        glyph_entry(
            "home.fill",
            None,
            &[square_layer("M_REG", 60.0), square_layer("M_BOLD", 40.0)],
        ),
    ]
    .join(",\n");

    let reg_master = r#"{
    axesValues = (0, 80);
    id = "M_REG";
    metricValues = ({ pos = 960; }, { pos = 960; }, { pos = 0; }, { pos = 0; }, { pos = 960; });
    name = Regular;
  }"#;
    let bold_master = format!(
        r#"{{
    axesValues = (0, 126);
    id = "M_BOLD";
    metricValues = ({{ pos = {bold_ascender}; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }});
    name = Bold;
  }}"#
    );
    let masters = if reverse_masters {
        format!("{bold_master},\n  {reg_master}")
    } else {
        format!("{reg_master},\n  {bold_master}")
    };

    let panose_param = if include_panose {
        ",\n  { name = panose; value = (5, 10, 1, 3, 1, 2, 2, 2, 2, 2); }"
    } else {
        ""
    };
    let plist = format!(
        r#"{{
.formatVersion = 3;
axes = (
  {{ name = Fill; tag = FILL; }},
  {{ name = Weight; tag = wght; }}
);
customParameters = (
  {{ name = "Use Typo Metrics"; value = 1; }}{panose_param}
);
familyName = "Test Icons";
fontMaster = (
  {masters}
);
glyphs = (
{glyphs}
);
instances = (
  {{ axesValues = (0, 80); name = Regular; }},
  {{ axesValues = (0, 126); name = Bold; }}
);
metrics = (
  {{ type = ascender; }},
  {{ type = "cap height"; }},
  {{ type = descender; }},
  {{ type = "italic angle"; }},
  {{ type = "x-height"; }}
);
properties = (
  {{ key = manufacturers; values = ({{ language = dflt; value = Test; }}); }},
  {{ key = designers; values = ({{ language = dflt; value = "Test Designer"; }}); }},
  {{ key = licenses; values = ({{ language = dflt; value = "Apache-2.0"; }}); }},
  {{ key = vendorID; value = TEST; }}
);
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}}"#
    );
    std::fs::create_dir_all(path.parent().unwrap()).expect("mkdir sources");
    std::fs::write(path, plist).expect("write minimal .glyphs");
}

fn write_two_axis_mapping_glyphs(path: &Path) {
    let glyphs = [
        glyph_entry(
            ".notdef",
            None,
            &[
                square_layer("M_24_REG", 120.0),
                square_layer("M_24_BOLD", 80.0),
                square_layer("M_48_REG", 160.0),
            ],
        ),
        glyph_entry(
            "home",
            Some(0xE88A),
            &[
                cubic_layer("M_24_REG", 120.0),
                cubic_layer("M_24_BOLD", 80.0),
                cubic_layer("M_48_REG", 160.0),
            ],
        ),
    ]
    .join(",\n");

    let plist = format!(
        r#"{{
.formatVersion = 3;
axes = (
  {{ name = "Optical Size"; tag = opsz; }},
  {{ name = Weight; tag = wght; }}
);
familyName = "Mapped Icons";
fontMaster = (
  {{
    axesValues = (24, 80);
    id = "M_24_REG";
    metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }});
    name = Regular;
  }},
  {{
    axesValues = (24, 126);
    id = "M_24_BOLD";
    metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }});
    name = Bold;
  }},
  {{
    axesValues = (48, 80);
    id = "M_48_REG";
    metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }});
    name = Large;
  }}
);
glyphs = (
{glyphs}
);
metrics = (
  {{ type = ascender; }},
  {{ type = "cap height"; }},
  {{ type = descender; }},
  {{ type = "italic angle"; }},
  {{ type = "x-height"; }}
);
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}}"#
    );
    std::fs::create_dir_all(path.parent().unwrap()).expect("mkdir sources");
    std::fs::write(path, plist).expect("write 2-axis .glyphs");
}

fn fill_wght_axes_json() -> &'static str {
    r#"[
    {
      "tag": "FILL",
      "name": "Fill",
      "min": 0,
      "default": 0,
      "max": 1,
      "map": [[0, 0], [1, 100]],
      "stat": [
        { "name": "Normal", "value": 0, "elidable": true },
        { "name": "Filled", "value": 1 }
      ]
    },
    {
      "tag": "wght",
      "name": "Weight",
      "min": 400,
      "default": 400,
      "max": 700,
      "map": [[400, 80], [700, 126]],
      "stat": [
        { "name": "Regular", "value": 400, "linked": 700, "elidable": true },
        { "name": "Bold", "value": 700 }
      ]
    }
  ]"#
}

fn write_minimal_glyphspackage(pkg: &Path, include_meta: bool, include_extra_unlisted: bool) {
    let glyphs_dir = pkg.join("glyphs");
    std::fs::create_dir_all(&glyphs_dir).expect("mkdir glyphs");

    let meta_param = if include_meta {
        r#"customParameters = (
  {
    name = "meta Table";
    value = (
      { tag = dlng; data = "und-Zsym"; },
      { tag = slng; data = "und-Zsym"; }
    );
  }
);"#
    } else {
        ""
    };

    std::fs::write(
        pkg.join("fontinfo.plist"),
        format!(
            r#"{{
.formatVersion = 3;
axes = (
  {{ name = Fill; tag = FILL; }},
  {{ name = Weight; tag = wght; }}
);
{meta_param}
familyName = "Package Icons";
fontMaster = (
  {{
    axesValues = (0, 80);
    id = "M_REG";
    metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }});
    name = Regular;
  }},
  {{
    axesValues = (0, 126);
    id = "M_BOLD";
    metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }});
    name = Bold;
  }}
);
metrics = (
  {{ type = ascender; }},
  {{ type = "cap height"; }},
  {{ type = descender; }},
  {{ type = "italic angle"; }},
  {{ type = "x-height"; }}
);
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}}"#
        ),
    )
    .expect("write fontinfo");

    std::fs::write(
        pkg.join("order.plist"),
        "(\n.notdef,\nh,\no,\nm,\ne,\nhome,\n\"home.fill\",\n\"home.alt_a\",\n\"home.alt_b\"\n)\n",
    )
    .expect("write order");

    for (file_name, gname, unicode, is_cubic) in [
        ("_notdef.glyph", ".notdef", None, false),
        ("h.glyph", "h", Some(b'h' as u32), false),
        ("o.glyph", "o", Some(b'o' as u32), false),
        ("m.glyph", "m", Some(b'm' as u32), false),
        ("e.glyph", "e", Some(b'e' as u32), false),
        ("home.glyph", "home", Some(0xE88A), true),
        ("home.fill.glyph", "home.fill", None, false),
        ("home.alt_a.glyph", "home.alt_a", None, false),
        ("home.alt_b.glyph", "home.alt_b", None, false),
    ] {
        let layers = if is_cubic {
            [cubic_layer("M_REG", 120.0), cubic_layer("M_BOLD", 80.0)]
        } else {
            [square_layer("M_REG", 100.0), square_layer("M_BOLD", 80.0)]
        };
        std::fs::write(
            glyphs_dir.join(file_name),
            glyph_entry(gname, unicode, &layers),
        )
        .expect("write glyph");
    }

    if include_extra_unlisted {
        let layers = [square_layer("M_REG", 100.0), square_layer("M_BOLD", 80.0)];
        std::fs::write(
            glyphs_dir.join("memo.glyph"),
            glyph_entry("memo", None, &layers),
        )
        .expect("write unlisted glyph");
    }
}

fn name_strings(fref: &FontRef<'_>, id: NameId) -> Vec<String> {
    let name = fref.name().expect("name table");
    let data = name.string_data();
    name.name_record()
        .iter()
        .filter(|r| r.name_id() == id)
        .filter_map(|r| r.string(data).ok().map(|s| s.chars().collect()))
        .collect()
}

#[test]
fn test_builtin_and_fontc_curve_modes_end_to_end() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_minimal_glyphs_file(&tmp.path().join("sources/Test.glyphs"), 960, false, false);
    let manifest_path = tmp.path().join("configs/test.json");
    std::fs::create_dir_all(manifest_path.parent().unwrap()).expect("mkdir configs");
    std::fs::write(
        &manifest_path,
        format!(
            r#"{{
  "source": "../sources/Test.glyphs",
  "elided_fallback_name": "Regular",
  "axes": {axes},
  "targets": {{
    "builtin": {{
      "output": "OUT/Builtin[wght].ttf",
      "drop_axes": ["FILL"]
    }}
  }}
}}"#,
            axes = fill_wght_axes_json()
        ),
    )
    .expect("write manifest");

    // Default CurveMode is CurveMode::Fontc (cu2qu); uniform metrics omit MVAR automatically,
    // and PANOSE is not hardcoded when absent from the source font.
    let fontc_fonts = Compiler::new([manifest_path.clone()])
        .compile()
        .expect("compile fontc");
    assert_eq!(fontc_fonts.len(), 1);
    let fref = FontRef::new(&fontc_fonts[0].bytes).expect("parse fontc ttf");
    assert_eq!(fref.fvar().expect("fvar").axis_count(), 1);
    assert!(fref.glyf().is_ok());
    assert!(fref.gvar().is_ok());
    assert!(
        fref.mvar().is_err(),
        "uniform master metrics must omit MVAR automatically"
    );
    assert_eq!(
        fref.os2().expect("os2").panose_10(),
        [0u8; 10],
        "PANOSE must not be hardcoded"
    );
    assert!(
        fref.cmap()
            .expect("cmap")
            .map_codepoint(0xE88Au32)
            .is_some()
    );

    // CurveMode::Builtin exercises the legacy tangent-preserving cubic-to-quadratic converter.
    let builtin_fonts = Compiler::new([manifest_path])
        .with_options(CompileOptions {
            curve_mode: CurveMode::Builtin,
            ..CompileOptions::default()
        })
        .compile()
        .expect("compile with CurveMode::Builtin");
    assert_eq!(builtin_fonts.len(), 1);
    assert!(FontRef::new(&builtin_fonts[0].bytes).is_ok());
}

#[test]
fn test_variation_model_synthesis_end_to_end() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_two_axis_mapping_glyphs(&tmp.path().join("sources/Mapped.glyphs"));
    let cfg_dir = tmp.path().join("configs");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir configs");

    let write_manifest = |name: &str, mappings_json: &str| {
        let p = cfg_dir.join(name);
        std::fs::write(
            &p,
            format!(
                r#"{{
  "source": "../sources/Mapped.glyphs",
  "elided_fallback_name": "Regular",
  "axes": [
    {{
      "tag": "opsz",
      "name": "Optical Size",
      "min": 24,
      "default": 24,
      "max": 48,
      "stat": [
        {{ "name": "24pt", "value": 24, "elidable": true }},
        {{ "name": "48pt", "value": 48 }}
      ]
    }},
    {{
      "tag": "wght",
      "name": "Weight",
      "min": 400,
      "default": 400,
      "max": 700,
      "map": [[400, 80], [700, 126]],
      "stat": [
        {{ "name": "Regular", "value": 400, "linked": 700, "elidable": true }},
        {{ "name": "Bold", "value": 700 }}
      ]
    }}
  ],
  "mappings": {mappings_json},
  "targets": {{
    "main": {{ "output": "OUT/Mapped.ttf" }}
  }}
}}"#
            ),
        )
        .expect("write manifest");
        p
    };

    // Sparse mapping (`out` omits `opsz`, inheriting `opsz=48` from `in`) must match explicit full
    // mapping when synthesized via VariationModel.
    let mapped_path = write_manifest(
        "mapped.json",
        r#"[{"name": "Bold 48pt", "in": {"opsz": 48, "wght": 126}, "out": {"wght": 110}}]"#,
    );
    let full_mapped_path = write_manifest(
        "full_mapped.json",
        r#"[{"name": "Bold 48pt", "in": {"opsz": 48, "wght": 126}, "out": {"opsz": 48, "wght": 110}}]"#,
    );
    let plain_path = write_manifest("plain.json", "[]");

    let fontc_opts = CompileOptions {
        curve_mode: CurveMode::Fontc,
        ..CompileOptions::default()
    };

    let synth_built = Compiler::new([mapped_path])
        .with_options(fontc_opts.clone())
        .compile()
        .expect("compile with VariationModel synthesis");
    let full_synth_built = Compiler::new([full_mapped_path])
        .with_options(fontc_opts.clone())
        .compile()
        .expect("compile full mapping with VariationModel synthesis");
    let plain_built = Compiler::new([plain_path])
        .with_options(fontc_opts)
        .compile()
        .expect("compile without mappings");

    let synth_ref = FontRef::new(&synth_built[0].bytes).expect("parse synth ttf");
    let full_synth_ref = FontRef::new(&full_synth_built[0].bytes).expect("parse full synth ttf");
    let plain_ref = FontRef::new(&plain_built[0].bytes).expect("parse plain ttf");
    assert_eq!(
        synth_ref
            .data_for_tag(Tag::new(b"gvar"))
            .unwrap()
            .as_bytes(),
        full_synth_ref
            .data_for_tag(Tag::new(b"gvar"))
            .unwrap()
            .as_bytes(),
        "sparse mapping out-axis inheritance must produce identical gvar to explicit full mapping"
    );
    assert_ne!(
        synth_ref
            .data_for_tag(Tag::new(b"gvar"))
            .unwrap()
            .as_bytes(),
        plain_ref
            .data_for_tag(Tag::new(b"gvar"))
            .unwrap()
            .as_bytes(),
        "VariationModel synthesis from mappings must alter gvar compared to unmapped masters"
    );
}

#[test]
fn test_prep_gasp_mvar_metadata_and_first_class_clone_of() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // Varying ascender across masters verifies MVAR is preserved when metrics genuinely vary,
    // and `panose` customParameter in source fontinfo is forwarded to OS/2.
    write_minimal_glyphs_file(&tmp.path().join("sources/Test.glyphs"), 980, false, true);
    let manifest_path = tmp.path().join("configs/clones.json");
    std::fs::create_dir_all(manifest_path.parent().unwrap()).expect("mkdir configs");
    std::fs::write(
        &manifest_path,
        format!(
            r#"{{
  "source": "../sources/Test.glyphs",
  "elided_fallback_name": "Regular",
  "axes": {axes},
  "targets": {{
    "main": {{
      "output": "OUT/TestIcons[wght].ttf",
      "drop_axes": ["FILL"]
    }},
    "alt": {{
      "output": "OUT/AltIcons[wght].ttf",
      "clone_of": "main",
      "family_name": "Alt Icons"
    }}
  }}
}}"#,
            axes = fill_wght_axes_json()
        ),
    )
    .expect("write manifest");

    let compile_targets = |targets: Vec<String>| {
        Compiler::new([manifest_path.clone()])
            .with_options(CompileOptions {
                targets,
                curve_mode: CurveMode::Fontc,
                ..CompileOptions::default()
            })
            .compile()
            .expect("compile clone_of test")
    };

    // Unconditional prep & gasp (when source has no gasp Table), MVAR emitted for varying metrics,
    // source PANOSE & name properties forwarded, and `;fontc ` kept on base & clone.
    let fonts = compile_targets(vec![]);
    assert_eq!(fonts.len(), 2);
    let base = fonts
        .iter()
        .find(|f| f.output_path == Path::new("OUT/TestIcons[wght].ttf"))
        .expect("base font");
    let clone = fonts
        .iter()
        .find(|f| f.output_path == Path::new("OUT/AltIcons[wght].ttf"))
        .expect("clone font");

    let base_ref = FontRef::new(&base.bytes).expect("parse base");
    assert!(base_ref.prep().is_ok());
    assert!(base_ref.gasp().is_ok());
    assert!(
        base_ref.mvar().is_ok(),
        "varying master metrics must preserve MVAR"
    );
    assert_eq!(
        base_ref.os2().expect("os2").panose_10(),
        [5, 10, 1, 3, 1, 2, 2, 2, 2, 2]
    );
    assert_ne!(
        base_ref.head().expect("head").flags().bits(),
        0,
        "fontc default head.flags kept"
    );
    assert!(
        name_strings(&base_ref, NameId::VERSION_STRING)
            .iter()
            .any(|s| s.contains(";fontc "))
    );
    assert!(
        name_strings(&base_ref, NameId::FAMILY_NAME)
            .iter()
            .any(|s| s == "Test Icons")
    );
    assert!(
        name_strings(&base_ref, NameId::DESIGNER)
            .iter()
            .any(|s| s == "Test Designer")
    );
    assert!(
        name_strings(&base_ref, NameId::LICENSE_DESCRIPTION)
            .iter()
            .any(|s| s == "Apache-2.0")
    );

    let clone_ref = FontRef::new(&clone.bytes).expect("parse clone");
    assert!(clone_ref.prep().is_ok());
    assert!(clone_ref.mvar().is_ok());
    assert!(
        name_strings(&clone_ref, NameId::VERSION_STRING)
            .iter()
            .any(|s| s.contains(";fontc "))
    );
    assert!(
        name_strings(&clone_ref, NameId::FAMILY_NAME)
            .iter()
            .any(|s| s == "Alt Icons")
    );
    assert!(
        name_strings(&clone_ref, NameId::FAMILY_NAME)
            .iter()
            .all(|s| s != "Test Icons")
    );
    assert!(
        name_strings(&clone_ref, NameId::POSTSCRIPT_NAME)
            .iter()
            .any(|s| s.contains("AltIcons"))
    );

    // Selecting ONLY the clone target emits only the clone (and bit-identical to the paired build).
    let clone_only = compile_targets(vec!["alt".to_owned()]);
    assert_eq!(clone_only.len(), 1);
    assert_eq!(clone_only[0].label, "alt");
    assert_eq!(
        clone_only[0].output_path,
        Path::new("OUT/AltIcons[wght].ttf")
    );
    assert_eq!(clone_only[0].bytes, clone.bytes);
}

#[test]
fn test_axis_dropping_stat_slicing_non_identity_default_and_rclt_rules() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // Place M_BOLD (design=126, inset=80) before M_REG (design=80, inset=100) so dropping the
    // non-identity wght axis must retain M_REG via design-space default matching.
    write_minimal_glyphs_file(&tmp.path().join("sources/Rev.glyphs"), 960, true, false);
    let manifest_path = tmp.path().join("configs/rev.json");
    std::fs::create_dir_all(manifest_path.parent().unwrap()).expect("mkdir configs");
    std::fs::write(
        &manifest_path,
        format!(
            r#"{{
  "source": "../sources/Rev.glyphs",
  "elided_fallback_name": "Regular",
  "axes": {axes},
  "rules": {{
    "manual": [
      {{
        "name": "excluded_glyph_rule",
        "if": {{ "FILL": [99, null] }},
        "sub": {{ "e": "home" }}
      }},
      {{
        "name": "fill_swap",
        "if": {{ "FILL": [99, null] }},
        "sub": {{ "home": "home.fill" }}
      }}
    ]
  }},
  "targets": {{
    "full": {{ "output": "OUT/Full[FILL,wght].ttf" }},
    "drop_wght": {{
      "output": "OUT/OnlyFill[FILL].ttf",
      "drop_axes": ["wght"],
      "exclude_glyphs": ["h", "o", "m", "e"]
    }}
  }}
}}"#,
            axes = fill_wght_axes_json()
        ),
    )
    .expect("write manifest");

    let built = Compiler::new([manifest_path])
        .with_options(CompileOptions {
            curve_mode: CurveMode::Fontc,
            ..CompileOptions::default()
        })
        .compile()
        .expect("compile full + dropped targets");
    assert_eq!(built.len(), 2);

    let full_ref = FontRef::new(
        &built
            .iter()
            .find(|f| f.output_path == Path::new("OUT/Full[FILL,wght].ttf"))
            .unwrap()
            .bytes,
    )
    .expect("parse full");
    assert_eq!(full_ref.stat().expect("full stat").design_axis_count(), 2);
    assert_eq!(full_ref.stat().expect("full stat").axis_value_count(), 4);
    assert_eq!(
        full_ref.os2().expect("os2").ach_vend_id().to_string(),
        "TEST"
    );

    let drop_ref = FontRef::new(
        &built
            .iter()
            .find(|f| f.output_path == Path::new("OUT/OnlyFill[FILL].ttf"))
            .unwrap()
            .bytes,
    )
    .expect("parse dropped");
    let fvar = drop_ref.fvar().expect("fvar");
    assert_eq!(fvar.axis_count(), 1);
    assert_eq!(fvar.axes().expect("axes")[0].axis_tag().to_string(), "FILL");
    assert_eq!(drop_ref.stat().expect("sliced stat").design_axis_count(), 1);
    assert_eq!(drop_ref.stat().expect("sliced stat").axis_value_count(), 2);

    let loca = drop_ref.loca(None).expect("loca");
    let glyf = drop_ref.glyf().expect("glyf");
    let notdef = loca
        .get_glyf(GlyphId::NOTDEF, &glyf)
        .expect("read .notdef")
        .expect("outline");
    assert_eq!(
        notdef.x_min(),
        100,
        "dropped non-identity wght axis must retain default master M_REG (x_min=100)"
    );

    let feature_tags: Vec<String> = drop_ref
        .gsub()
        .expect("gsub")
        .feature_list()
        .expect("feature_list")
        .feature_records()
        .iter()
        .map(|r| r.feature_tag().to_string())
        .collect();
    assert!(
        feature_tags.iter().any(|t| t == "rclt"),
        "got {feature_tags:?}"
    );
}

#[test]
fn test_manifest_presets_family_name_aliases_meta_and_compile_to_dir() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp
        .path()
        .join("sources/TestIcons[FILL,wght].glyphspackage");
    write_minimal_glyphspackage(&pkg, true, true);

    let cfg_dir = tmp.path().join("configs");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir configs");
    std::fs::write(
        cfg_dir.join("icons.nam"),
        "0xE88A home\n0xF001 excluded_alias\n0xF002 kept_alias\n",
    )
    .expect("write nam");

    let manifest_path = cfg_dir.join("manifest.json");
    std::fs::write(
        &manifest_path,
        format!(
            r#"{{
  "source": "../sources/TestIcons[FILL,wght].glyphspackage",
  "codepoints": "icons.nam",
  "elided_fallback_name": "Regular",
  "axes": {axes},
  "ligatures": {{
    "aliases": {{
      "excluded_alias": "home",
      "kept_alias": "home"
    }},
    "codepoint_only_aliases": ["kept_alias"]
  }},
  "presets": {{
    "custom": {{
      "exclude": ["\\.alt_b$"],
      "exclude_glyphs": ["excluded_alias"],
      "exclude_siblings": [
        {{ "when_present": "\\.alt_a$", "exclude": "\\.alt_b$" }}
      ]
    }}
  }},
  "targets": {{
    "nofill": {{
      "output": "OUT/TestIcons[wght].ttf",
      "preset": "custom",
      "family_name": "Custom Icons",
      "drop_axes": ["FILL"],
      "rename": {{
        "\\.alt_a$": ""
      }}
    }}
  }}
}}"#,
            axes = fill_wght_axes_json()
        ),
    )
    .expect("write manifest.json");

    let listed = Compiler::new([manifest_path.clone()])
        .list_targets()
        .expect("list_targets");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "nofill");

    let out_dir = tmp.path().join("built_out");
    let written = Compiler::new([manifest_path])
        .with_options(CompileOptions {
            curve_mode: CurveMode::Fontc,
            ..CompileOptions::default()
        })
        .compile_to_dir(&out_dir)
        .expect("compile_to_dir");

    let expected_path = out_dir.join("OUT/TestIcons[wght].ttf");
    assert_eq!(written, vec![expected_path.clone()]);
    let bytes = std::fs::read(&expected_path).expect("read written ttf");
    let fref = FontRef::new(&bytes).expect("parse written ttf");

    assert!(
        name_strings(&fref, NameId::FAMILY_NAME)
            .iter()
            .any(|s| s == "Custom Icons")
    );
    assert!(
        fref.meta().is_ok(),
        "meta Table custom parameter must populate OpenType meta table"
    );

    let cmap = fref.cmap().expect("cmap");
    assert!(
        cmap.map_codepoint(0xE88Au32).is_some(),
        "primary codepoint must be mapped"
    );
    assert!(
        cmap.map_codepoint(0xF002u32).is_some(),
        "kept_alias codepoint must merge into home"
    );
    assert!(
        cmap.map_codepoint(0xF001u32).is_none(),
        "excluded_alias codepoint must not leak into cmap"
    );

    let gsub_tags: Vec<String> = fref
        .gsub()
        .expect("gsub")
        .feature_list()
        .expect("feature_list")
        .feature_records()
        .iter()
        .map(|r| r.feature_tag().to_string())
        .collect();
    assert!(
        gsub_tags.iter().any(|t| t == "rlig"),
        "ligatures must emit rlig, got {gsub_tags:?}"
    );
    // Unlisted `memo.glyph` must be loaded and preserved in the compiled font.
    let num_glyphs = fref.maxp().expect("maxp").num_glyphs();
    assert_eq!(num_glyphs, 8);
    let post = fref.post().expect("post");
    assert!(
        (0..num_glyphs).any(|gid| post.glyph_name(GlyphId16::new(gid)) == Some("memo")),
        "unlisted memo.glyph must appear in post glyph names"
    );
}

#[test]
fn test_list_targets_target_filtering_and_validation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg_dir = tmp.path().join("configs");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir configs");

    let m1 = cfg_dir.join("m1.json");
    std::fs::write(
        &m1,
        r#"{
  "source": "../sources/A.glyphspackage",
  "targets": {
    "a": { "output": "OUT/A.ttf" },
    "a-clone": { "output": "OUT/AClone.ttf", "clone_of": "a", "family_name": "A Clone" }
  }
}"#,
    )
    .expect("write m1");

    let m2 = cfg_dir.join("m2.json");
    std::fs::write(
        &m2,
        r#"{
  "source": "../sources/B.glyphspackage",
  "targets": {
    "b": { "output": "OUT/A.ttf" }
  }
}"#,
    )
    .expect("write m2");

    // list_targets works without loading font sources.
    let listed = Compiler::new([m1.clone()])
        .list_targets()
        .expect("list_targets");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, "a");
    assert_eq!(listed[0].clone_of, None);
    assert_eq!(listed[1].id, "a-clone");
    assert_eq!(listed[1].clone_of.as_deref(), Some("a"));

    // Unknown target ID fails fast before reading any font source.
    let err = Compiler::new([m1.clone()])
        .with_options(CompileOptions {
            targets: vec!["nonexistent".to_owned()],
            ..CompileOptions::default()
        })
        .compile()
        .expect_err("unknown target must error");
    assert!(err.to_string().contains("nonexistent"));

    // Duplicate output path across manifests fails fast.
    let dup_err = Compiler::new([m1.clone(), m2.clone()])
        .compile()
        .expect_err("duplicate output across manifests must error");
    assert!(dup_err.to_string().contains("Duplicate output path"));

    // --source override with multiple manifests is rejected.
    let src_err = Compiler::new([m1, m2])
        .with_options(CompileOptions {
            source: Some(PathBuf::from("override.glyphspackage")),
            ..CompileOptions::default()
        })
        .list_targets()
        .expect_err("--source with multiple manifests must error");
    assert!(src_err.to_string().contains("--source"));
}

#[test]
fn test_streaming_caller_thread_zero_disk_and_error_cancellation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp.path().join("sources/Stream.glyphspackage");
    write_minimal_glyphspackage(&pkg, false, false);
    let manifest_path = tmp.path().join("configs/stream.json");
    std::fs::create_dir_all(manifest_path.parent().unwrap()).expect("mkdir configs");
    std::fs::write(
        &manifest_path,
        format!(
            r#"{{
  "source": "../sources/Stream.glyphspackage",
  "elided_fallback_name": "Regular",
  "axes": {axes},
  "targets": {{
    "full": {{ "output": "OUT/TestIcons[FILL,wght].ttf" }},
    "nofill": {{ "output": "OUT/TestIcons[wght].ttf", "drop_axes": ["FILL"] }}
  }}
}}"#,
            axes = fill_wght_axes_json()
        ),
    )
    .expect("write stream.json");

    let caller_tid = std::thread::current().id();
    let opts = CompileOptions {
        parallel_fonts: 2,
        curve_mode: CurveMode::Fontc,
        ..CompileOptions::default()
    };

    let mut streamed = Vec::new();
    Compiler::new([manifest_path.clone()])
        .with_options(opts.clone())
        .compile_streaming(|font| {
            assert_eq!(std::thread::current().id(), caller_tid);
            assert!(FontRef::new(&font.bytes).is_ok());
            streamed.push(font.output_path);
            Ok(())
        })
        .expect("streaming compile");
    streamed.sort();
    assert_eq!(
        streamed,
        vec![
            PathBuf::from("OUT/TestIcons[FILL,wght].ttf"),
            PathBuf::from("OUT/TestIcons[wght].ttf")
        ]
    );
    assert!(!tmp.path().join("OUT").exists());
    assert!(!tmp.path().join("configs/OUT").exists());

    // Callback error must cancel remaining streaming and propagate cleanly.
    let mut seen = 0usize;
    let err = Compiler::new([manifest_path])
        .with_options(opts)
        .compile_streaming(|_font| {
            seen += 1;
            Err(Error::InvalidConfig("stop after first".to_owned()))
        })
        .expect_err("callback error must propagate");
    assert_eq!(seen, 1);
    assert!(err.to_string().contains("stop after first"));
}

#[test]
fn test_dropped_axis_dotless_orphan_omitted_from_ligatures() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let pkg = tmp
        .path()
        .join("sources/TestIcons[FILL,wght].glyphspackage");
    // Includes unencoded, dotless `memo` alongside `h`, `o`, `m`, `e`, `home`.
    write_minimal_glyphspackage(&pkg, false, true);

    let cfg_dir = tmp.path().join("configs");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir configs");
    std::fs::write(cfg_dir.join("icons.nam"), "0xE88A home\n").expect("write nam");

    let manifest_path = cfg_dir.join("orphan.json");
    std::fs::write(
        &manifest_path,
        format!(
            r#"{{
  "source": "../sources/TestIcons[FILL,wght].glyphspackage",
  "codepoints": "icons.nam",
  "axes": {axes},
  "rules": {{
    "manual": [
      {{
        "if": {{ "FILL": [99, null] }},
        "sub": {{ "home": "memo" }}
      }}
    ]
  }},
  "ligatures": {{
    "aliases": {{
      "note": "memo"
    }}
  }},
  "targets": {{
    "nofill": {{ "output": "OUT/TestIcons[wght].ttf", "drop_axes": ["FILL"] }}
  }}
}}"#,
            axes = fill_wght_axes_json()
        ),
    )
    .expect("write orphan.json");

    let mut compiled = Vec::new();
    Compiler::new([manifest_path])
        .with_options(CompileOptions {
            curve_mode: CurveMode::Fontc,
            ..CompileOptions::default()
        })
        .compile_streaming(|font| {
            compiled.push(font);
            Ok(())
        })
        .expect("dropped-axis dotless orphan must be pruned before generating ligatures");
    assert_eq!(compiled.len(), 1);
    assert!(FontRef::new(&compiled[0].bytes).is_ok());
}

#[test]
fn test_inapplicable_manual_rules_do_not_block_auto_rules() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src_path = tmp.path().join("sources/Rules.glyphs");
    std::fs::create_dir_all(src_path.parent().unwrap()).expect("mkdir sources");
    let glyphs = [
        glyph_entry(
            ".notdef",
            None,
            &[square_layer("M_REG", 100.0), square_layer("M_BOLD", 80.0)],
        ),
        glyph_entry(
            "home",
            Some(0xE88A),
            &[square_layer("M_REG", 120.0), square_layer("M_BOLD", 80.0)],
        ),
        glyph_entry(
            "home.bold",
            None,
            &[square_layer("M_REG", 60.0), square_layer("M_BOLD", 40.0)],
        ),
        glyph_entry(
            "home.fill_only",
            None,
            &[square_layer("M_REG", 50.0), square_layer("M_BOLD", 30.0)],
        ),
        glyph_entry(
            "star",
            Some(0xE838),
            &[square_layer("M_REG", 120.0), square_layer("M_BOLD", 80.0)],
        ),
        glyph_entry(
            "star.bold",
            None,
            &[square_layer("M_REG", 60.0), square_layer("M_BOLD", 40.0)],
        ),
    ]
    .join(",\n");
    let plist = format!(
        r#"{{
.formatVersion = 3;
axes = ({{ name = Fill; tag = FILL; }}, {{ name = Weight; tag = wght; }});
familyName = "Rule Icons";
fontMaster = (
  {{ axesValues = (0, 80); id = "M_REG"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = Regular; }},
  {{ axesValues = (0, 126); id = "M_BOLD"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = Bold; }}
);
glyphs = ({glyphs});
metrics = ({{ type = ascender; }}, {{ type = "cap height"; }}, {{ type = descender; }}, {{ type = "italic angle"; }}, {{ type = "x-height"; }});
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}}"#
    );
    std::fs::write(&src_path, plist).expect("write glyphs");

    let cfg_dir = tmp.path().join("configs");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir configs");
    let manifest_path = cfg_dir.join("rules.json");
    // `home` manual rule references dropped axis FILL; `star` manual rule references missing glyph.
    // Neither should block the `wght` auto rule on the `nofill` target.
    std::fs::write(
        &manifest_path,
        format!(
            r#"{{
  "source": "../sources/Rules.glyphs",
  "axes": {axes},
  "rules": {{
    "manual": [
      {{ "if": {{ "FILL": [99, null] }}, "sub": {{ "home": "home.fill_only" }} }},
      {{ "if": {{ "wght": [100, null] }}, "sub": {{ "star": "star.missing" }} }}
    ],
    "auto": [
      {{ "if": {{ "wght": [100, null] }}, "substitutions": {{ "bold": null }} }}
    ]
  }},
  "targets": {{
    "nofill": {{ "output": "OUT/Rules[wght].ttf", "drop_axes": ["FILL"] }}
  }}
}}"#,
            axes = fill_wght_axes_json()
        ),
    )
    .expect("write manifest");

    let built = Compiler::new([manifest_path])
        .compile()
        .expect("compile rules");
    let fref = FontRef::new(&built[0].bytes).expect("parse ttf");
    let feature_tags: Vec<String> = fref
        .gsub()
        .expect("gsub")
        .feature_list()
        .expect("feature_list")
        .feature_records()
        .iter()
        .map(|r| r.feature_tag().to_string())
        .collect();
    assert!(
        feature_tags.iter().any(|t| t == "rclt"),
        "expected auto rclt rule to survive, got {feature_tags:?}"
    );
}

#[test]
fn test_alias_regex_and_normalized_exclusion_and_no_fallback_after_merge() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src_path = tmp.path().join("sources/Aliases.glyphs");
    std::fs::create_dir_all(src_path.parent().unwrap()).expect("mkdir sources");
    let mut glyph_entries = vec![
        glyph_entry(
            ".notdef",
            None,
            &[square_layer("M_REG", 100.0), square_layer("M_BOLD", 80.0)],
        ),
        glyph_entry(
            "home",
            Some(0xE88A),
            &[square_layer("M_REG", 120.0), square_layer("M_BOLD", 80.0)],
        ),
        glyph_entry(
            "old_home",
            Some(0xE999),
            &[square_layer("M_REG", 120.0), square_layer("M_BOLD", 80.0)],
        ),
    ];
    for (name, ch) in [
        ("h", b'h'),
        ("o", b'o'),
        ("m", b'm'),
        ("e", b'e'),
        ("l", b'l'),
        ("d", b'd'),
        ("underscore", b'_'),
    ] {
        glyph_entries.push(glyph_entry(
            name,
            Some(ch as u32),
            &[square_layer("M_REG", 200.0), square_layer("M_BOLD", 180.0)],
        ));
    }
    let glyphs = glyph_entries.join(",\n");
    let plist = format!(
        r#"{{
.formatVersion = 3;
axes = ({{ name = Fill; tag = FILL; }}, {{ name = Weight; tag = wght; }});
familyName = "Alias Icons";
fontMaster = (
  {{ axesValues = (0, 80); id = "M_REG"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = Regular; }},
  {{ axesValues = (0, 126); id = "M_BOLD"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = Bold; }}
);
glyphs = ({glyphs});
metrics = ({{ type = ascender; }}, {{ type = "cap height"; }}, {{ type = descender; }}, {{ type = "italic angle"; }}, {{ type = "x-height"; }});
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}}"#
    );
    std::fs::write(&src_path, plist).expect("write glyphs");

    let cfg_dir = tmp.path().join("configs");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir configs");
    std::fs::write(
        cfg_dir.join("icons.nam"),
        "0xE88A home\n0xE901 old_home\n0xE902 10k\n0xE903 drop_me\n",
    )
    .expect("write nam");
    let manifest_path = cfg_dir.join("aliases.json");
    std::fs::write(
        &manifest_path,
        format!(
            r#"{{
  "source": "../sources/Aliases.glyphs",
  "codepoints": "icons.nam",
  "axes": {axes},
  "ligatures": {{
    "aliases": {{
      "old_home": "home",
      "10k": "home",
      "drop_me": "home"
    }}
  }},
  "targets": {{
    "nofill": {{
      "output": "OUT/Aliases[wght].ttf",
      "drop_axes": ["FILL"],
      "exclude_glyphs": ["_10k"],
      "exclude": ["^drop_"]
    }}
  }}
}}"#,
            axes = fill_wght_axes_json()
        ),
    )
    .expect("write manifest");

    let built = Compiler::new([manifest_path])
        .compile()
        .expect("compile aliases");
    let fref = FontRef::new(&built[0].bytes).expect("parse ttf");
    let cmap = fref.cmap().expect("cmap");
    // `old_home`'s .nam codepoint merged into `home`; its .glyphs unicode 0xE999 did NOT leak back.
    assert!(cmap.map_codepoint(0xE88Au32).is_some());
    assert_eq!(cmap.map_codepoint(0xE901u32), cmap.map_codepoint(0xE88Au32));
    assert!(cmap.map_codepoint(0xE999u32).is_none());
    // `_10k` excluded alias `10k`, and `^drop_` excluded `drop_me` from codepoint merging.
    assert!(cmap.map_codepoint(0xE902u32).is_none());
    assert!(cmap.map_codepoint(0xE903u32).is_none());
}

#[test]
fn test_drop_axes_orphan_pruning_ignores_alias_merges_and_keeps_unlisted_canonical() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src_path = tmp.path().join("sources/OrphanAliases.glyphs");
    std::fs::create_dir_all(src_path.parent().unwrap()).expect("mkdir sources");
    let icon_layers = || [square_layer("M_REG", 120.0), square_layer("M_BOLD", 80.0)];
    let mut glyph_entries = vec![
        glyph_entry(
            ".notdef",
            None,
            &[square_layer("M_REG", 100.0), square_layer("M_BOLD", 80.0)],
        ),
        glyph_entry("home", Some(0xE88A), &icon_layers()),
        glyph_entry("home.fill", None, &icon_layers()),
        glyph_entry("star", Some(0xE838), &icon_layers()),
        glyph_entry("memo", None, &icon_layers()),
        glyph_entry("old_home", Some(0xE999), &icon_layers()),
        glyph_entry("note", None, &icon_layers()),
    ];
    for (name, ch) in [
        ("a", b'a'),
        ("d", b'd'),
        ("e", b'e'),
        ("f", b'f'),
        ("g", b'g'),
        ("h", b'h'),
        ("k", b'k'),
        ("l", b'l'),
        ("m", b'm'),
        ("n", b'n'),
        ("o", b'o'),
        ("p", b'p'),
        ("r", b'r'),
        ("s", b's'),
        ("t", b't'),
        ("v", b'v'),
        ("underscore", b'_'),
    ] {
        glyph_entries.push(glyph_entry(
            name,
            Some(ch as u32),
            &[square_layer("M_REG", 200.0), square_layer("M_BOLD", 180.0)],
        ));
    }
    let glyphs = glyph_entries.join(",\n");
    let plist = format!(
        r#"{{
.formatVersion = 3;
axes = ({{ name = Fill; tag = FILL; }}, {{ name = Weight; tag = wght; }});
familyName = "Orphan Alias Icons";
fontMaster = (
  {{ axesValues = (0, 80); id = "M_REG"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = Regular; }},
  {{ axesValues = (0, 126); id = "M_BOLD"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = Bold; }}
);
glyphs = ({glyphs});
metrics = ({{ type = ascender; }}, {{ type = "cap height"; }}, {{ type = descender; }}, {{ type = "italic angle"; }}, {{ type = "x-height"; }});
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}}"#
    );
    std::fs::write(&src_path, plist).expect("write glyphs");

    let cfg_dir = tmp.path().join("configs");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir configs");
    // `star` is intentionally unlisted in `.nam` to verify it keeps `0xE838` alongside `fav_star`.
    std::fs::write(
        cfg_dir.join("icons.nam"),
        "0xE88A home\n0xE901 old_home\n0xF010 note\n0xF011 ghost_note\n0xF002 kept_home\n0xF003 fav_star\n",
    )
    .expect("write nam");
    let manifest_path = cfg_dir.join("orphan_aliases.json");
    std::fs::write(
        &manifest_path,
        format!(
            r#"{{
  "source": "../sources/OrphanAliases.glyphs",
  "codepoints": "icons.nam",
  "axes": {axes},
  "rules": {{
    "manual": [
      {{ "if": {{ "FILL": [99, null] }}, "sub": {{ "home": "home.fill" }} }},
      {{ "if": {{ "FILL": [99, null] }}, "sub": {{ "star": "memo" }} }}
    ]
  }},
  "ligatures": {{
    "aliases": {{
      "old_home": "home.fill",
      "note": "memo",
      "ghost_note": "memo",
      "kept_home": "home",
      "fav_star": "star"
    }}
  }},
  "targets": {{
    "nofill": {{
      "output": "OUT/OrphanAliases[wght].ttf",
      "drop_axes": ["FILL"]
    }}
  }}
}}"#,
            axes = fill_wght_axes_json()
        ),
    )
    .expect("write manifest");

    let built = Compiler::new([manifest_path])
        .compile()
        .expect("compile orphan aliases");
    let fref = FontRef::new(&built[0].bytes).expect("parse ttf");
    let num_glyphs = fref.maxp().expect("maxp").num_glyphs();
    let post = fref.post().expect("post");
    let post_names: Vec<&str> = (0..num_glyphs)
        .filter_map(|gid| post.glyph_name(GlyphId16::new(gid)))
        .collect();
    assert!(!post_names.contains(&"home.fill"));
    assert!(
        !post_names.contains(&"memo"),
        "unencoded dropped-rule RHS must be pruned despite `.nam` aliases pointing at it"
    );

    let cmap = fref.cmap().expect("cmap");
    let name_for_cp = |cp: u32| {
        cmap.map_codepoint(cp)
            .and_then(|gid| GlyphId16::try_from(gid).ok())
            .and_then(|gid16| post.glyph_name(gid16))
    };
    // Aliases targeting pruned orphans are not removed, so exported alias glyphs keep `.nam` CPs.
    assert_eq!(name_for_cp(0xE901), Some("old_home"));
    assert_eq!(name_for_cp(0xE999), None);
    assert_eq!(name_for_cp(0xF010), Some("note"));
    assert_eq!(name_for_cp(0xF011), None);
    // Surviving aliases merge onto both listed (`home`) and unlisted (`star`) canonical glyphs.
    assert_eq!(name_for_cp(0xE88A), Some("home"));
    assert_eq!(name_for_cp(0xF002), Some("home"));
    assert_eq!(name_for_cp(0xE838), Some("star"));
    assert_eq!(name_for_cp(0xF003), Some("star"));
}

#[test]
fn test_unprefixed_leading_digit_and_unrepresentable_glyphs_compile_end_to_end() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src_path = tmp.path().join("sources/Digits.glyphs");
    std::fs::create_dir_all(src_path.parent().unwrap()).expect("mkdir sources");
    let icon_layers = || [square_layer("M_REG", 120.0), square_layer("M_BOLD", 80.0)];
    let mut glyph_entries = vec![
        glyph_entry(
            ".notdef",
            None,
            &[square_layer("M_REG", 100.0), square_layer("M_BOLD", 80.0)],
        ),
        glyph_entry("home", Some(0xE88A), &icon_layers()),
        glyph_entry("10k", Some(0xE950), &icon_layers()),
        glyph_entry("10k.fill", None, &icon_layers()),
        glyph_entry("-ab", None, &icon_layers()),
        glyph_entry("a+b", None, &icon_layers()),
    ];
    for (name, ch) in [
        ("h", Some(b'h' as u32)),
        ("o", Some(b'o' as u32)),
        ("m", Some(b'm' as u32)),
        ("e", Some(b'e' as u32)),
        ("digit_zero", Some(b'0' as u32)),
    ] {
        glyph_entries.push(glyph_entry(name, ch, &icon_layers()));
    }
    let plist = format!(
        r#"{{
.formatVersion = 3;
axes = ({{ name = Fill; tag = FILL; }}, {{ name = Weight; tag = wght; }});
familyName = "Digit Icons";
fontMaster = (
  {{ axesValues = (0, 80); id = "M_REG"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = Regular; }},
  {{ axesValues = (0, 126); id = "M_BOLD"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = Bold; }}
);
glyphs = ({glyphs});
metrics = ({{ type = ascender; }}, {{ type = "cap height"; }}, {{ type = descender; }}, {{ type = "italic angle"; }}, {{ type = "x-height"; }});
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}}"#,
        glyphs = glyph_entries.join(",\n")
    );
    std::fs::write(&src_path, plist).expect("write glyphs");

    let cfg_dir = tmp.path().join("configs");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir configs");
    std::fs::write(
        cfg_dir.join("icons.nam"),
        "0xE88A home\n0xE951 10k\n0xE952 ten_k\n0xE953 ten_k_fill\n",
    )
    .expect("write nam");
    let manifest_path = cfg_dir.join("digits.json");
    std::fs::write(
        &manifest_path,
        format!(
            r#"{{
  "source": "../sources/Digits.glyphs",
  "codepoints": "icons.nam",
  "axes": {axes},
  "ligatures": {{
    "aliases": {{
      "ten_k": "10k",
      "ten_k_fill": "10k.fill",
      "dash_icon": "-ab",
      "plus_icon": "a+b"
    }}
  }},
  "targets": {{
    "full": {{ "output": "OUT/Digits.ttf" }}
  }}
}}"#,
            axes = fill_wght_axes_json()
        ),
    )
    .expect("write manifest");

    let built = Compiler::new([manifest_path])
        .with_options(CompileOptions {
            curve_mode: CurveMode::Fontc,
            ..CompileOptions::default()
        })
        .compile()
        .expect("unrepresentable FEA glyph targets must be skipped without parse error");
    let fref = FontRef::new(&built[0].bytes).expect("parse ttf");
    let cmap = fref.cmap().expect("cmap");
    let post = fref.post().expect("post");
    let name_for_cp = |cp: u32| {
        cmap.map_codepoint(cp)
            .and_then(|gid| GlyphId16::try_from(gid).ok())
            .and_then(|gid16| post.glyph_name(gid16))
    };
    assert_eq!(name_for_cp(0xE88A), Some("home"));
    assert_eq!(name_for_cp(0xE951), Some("10k"));
    assert_eq!(name_for_cp(0xE952), Some("10k"));
    assert_eq!(name_for_cp(0xE950), None);
    assert_eq!(name_for_cp(0xE953), None);
    let gsub_tags: Vec<String> = fref
        .gsub()
        .expect("gsub")
        .feature_list()
        .expect("feature_list")
        .feature_records()
        .iter()
        .map(|r| r.feature_tag().to_string())
        .collect();
    assert!(gsub_tags.iter().any(|t| t == "rlig"), "got {gsub_tags:?}");
}

#[test]
fn test_coexisting_prefixed_and_unprefixed_leading_digit_glyphs_no_cmap_conflict() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src_path = tmp.path().join("sources/Coexist.glyphs");
    std::fs::create_dir_all(src_path.parent().unwrap()).expect("mkdir sources");
    let icon_layers = || [square_layer("M_REG", 120.0), square_layer("M_BOLD", 80.0)];
    let mut glyph_entries = vec![
        glyph_entry(
            ".notdef",
            None,
            &[square_layer("M_REG", 100.0), square_layer("M_BOLD", 80.0)],
        ),
        glyph_entry("home", Some(0xE88A), &icon_layers()),
        glyph_entry("_10k", Some(0xE950), &icon_layers()),
        glyph_entry("10k", Some(0xE955), &icon_layers()),
        glyph_entry("_20k", Some(0xE960), &icon_layers()),
        glyph_entry("20k", Some(0xE965), &icon_layers()),
        glyph_entry("_30k", None, &icon_layers()),
        glyph_entry("30k", None, &icon_layers()),
    ];
    for (name, ch) in [
        ("h", b'h'),
        ("o", b'o'),
        ("m", b'm'),
        ("e", b'e'),
        ("t", b't'),
        ("n", b'n'),
        ("k", b'k'),
        ("underscore", b'_'),
        ("digit_zero", b'0'),
        ("digit_one", b'1'),
        ("digit_two", b'2'),
        ("digit_three", b'3'),
    ] {
        glyph_entries.push(glyph_entry(name, Some(ch as u32), &icon_layers()));
    }
    let plist = format!(
        r#"{{
.formatVersion = 3;
axes = ({{ name = Fill; tag = FILL; }}, {{ name = Weight; tag = wght; }});
familyName = "Coexist Icons";
fontMaster = (
  {{ axesValues = (0, 80); id = "M_REG"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = Regular; }},
  {{ axesValues = (0, 126); id = "M_BOLD"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = Bold; }}
);
glyphs = ({glyphs});
metrics = ({{ type = ascender; }}, {{ type = "cap height"; }}, {{ type = descender; }}, {{ type = "italic angle"; }}, {{ type = "x-height"; }});
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}}"#,
        glyphs = glyph_entries.join(",\n")
    );
    std::fs::write(&src_path, plist).expect("write glyphs");

    let cfg_dir = tmp.path().join("configs");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir configs");
    std::fs::write(
        cfg_dir.join("icons.nam"),
        "0xE88A home\n0xE951 10k\n0xE952 ten_k\n0xE961 20k\n0xE971 30k\n",
    )
    .expect("write nam");
    let manifest_path = cfg_dir.join("coexist.json");
    std::fs::write(
        &manifest_path,
        format!(
            r#"{{
  "source": "../sources/Coexist.glyphs",
  "codepoints": "icons.nam",
  "axes": {axes},
  "ligatures": {{
    "aliases": {{
      "ten_k": "10k",
      "20k": "home"
    }}
  }},
  "targets": {{
    "full": {{ "output": "OUT/Full.ttf" }},
    "nofill": {{ "output": "OUT/NoFill.ttf", "drop_axes": ["FILL"] }},
    "only_unprefixed": {{ "output": "OUT/OnlyUnprefixed.ttf", "exclude": ["^_10k$"] }}
  }}
}}"#,
            axes = fill_wght_axes_json()
        ),
    )
    .expect("write manifest");

    let built = Compiler::new([manifest_path])
        .with_options(CompileOptions {
            curve_mode: CurveMode::Fontc,
            ..CompileOptions::default()
        })
        .compile()
        .expect("coexisting _10k and 10k must compile without CmapConflict");
    assert_eq!(built.len(), 3);

    for path in ["OUT/Full.ttf", "OUT/NoFill.ttf"] {
        let font = built
            .iter()
            .find(|f| f.output_path == Path::new(path))
            .expect("target font");
        let fref = FontRef::new(&font.bytes).expect("parse ttf");
        let cmap = fref.cmap().expect("cmap");
        let post = fref.post().expect("post");
        let name_for_cp = |cp: u32| {
            cmap.map_codepoint(cp)
                .and_then(|gid| GlyphId16::try_from(gid).ok())
                .and_then(|gid16| post.glyph_name(gid16))
        };
        assert_eq!(name_for_cp(0xE951), Some("_10k"), "{path}");
        assert_eq!(name_for_cp(0xE952), Some("_10k"), "{path}");
        assert_eq!(name_for_cp(0xE950), None, "{path}");
        assert_eq!(name_for_cp(0xE955), Some("10k"), "{path}");
        // `20k -> home` removes `_20k` without wiping coexisting `20k`'s own source unicode.
        assert_eq!(name_for_cp(0xE88A), Some("home"), "{path}");
        assert_eq!(name_for_cp(0xE961), Some("home"), "{path}");
        assert_eq!(name_for_cp(0xE960), None, "{path}");
        assert_eq!(name_for_cp(0xE965), Some("20k"), "{path}");
        // Unencoded `30k` stays unencoded while `_30k` receives `0xE971`.
        assert_eq!(name_for_cp(0xE971), Some("_30k"), "{path}");
    }

    // When `_10k` is excluded via raw regex, `10k` receives the normalized `.nam`/alias codepoints.
    let only = built
        .iter()
        .find(|f| f.output_path == Path::new("OUT/OnlyUnprefixed.ttf"))
        .expect("only_unprefixed font");
    let only_ref = FontRef::new(&only.bytes).expect("parse ttf");
    let cmap = only_ref.cmap().expect("cmap");
    let post = only_ref.post().expect("post");
    let name_for_cp = |cp: u32| {
        cmap.map_codepoint(cp)
            .and_then(|gid| GlyphId16::try_from(gid).ok())
            .and_then(|gid16| post.glyph_name(gid16))
    };
    assert_eq!(name_for_cp(0xE951), Some("10k"));
    assert_eq!(name_for_cp(0xE952), Some("10k"));
    assert_eq!(name_for_cp(0xE955), None);
}

#[test]
fn test_drop_axes_ignores_off_default_masters_on_surviving_point_axis() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src_path = tmp.path().join("sources/PointAxis.glyphs");
    std::fs::create_dir_all(src_path.parent().unwrap()).expect("mkdir sources");
    let layers = || {
        [
            square_layer("M_REG", 120.0),
            square_layer("M_BOLD", 80.0),
            square_layer("M_OFF", 60.0),
        ]
    };
    let plist = format!(
        r#"{{
.formatVersion = 3;
axes = (
  {{ name = Fill; tag = FILL; }},
  {{ name = Roundness; tag = ROND; }},
  {{ name = Weight; tag = wght; }}
);
familyName = "Point Axis Icons";
fontMaster = (
  {{ axesValues = (0, 0, 80); id = "M_REG"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = Regular; }},
  {{ axesValues = (0, 0, 126); id = "M_BOLD"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = Bold; }},
  {{ axesValues = (100, 100, 126); id = "M_OFF"; metricValues = ({{ pos = 960; }}, {{ pos = 960; }}, {{ pos = 0; }}, {{ pos = 0; }}, {{ pos = 960; }}); name = OffPoint; }}
);
glyphs = (
  {notdef},
  {home}
);
metrics = ({{ type = ascender; }}, {{ type = "cap height"; }}, {{ type = descender; }}, {{ type = "italic angle"; }}, {{ type = "x-height"; }});
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}}"#,
        notdef = glyph_entry(".notdef", None, &layers()),
        home = glyph_entry("home", Some(0xE88A), &layers()),
    );
    std::fs::write(&src_path, plist).expect("write glyphs");

    let cfg_dir = tmp.path().join("configs");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir configs");
    let manifest_path = cfg_dir.join("point.json");
    std::fs::write(
        &manifest_path,
        r#"{
  "source": "../sources/PointAxis.glyphs",
  "axes": [
    { "tag": "FILL", "name": "Fill", "min": 0, "default": 0, "max": 0 },
    { "tag": "ROND", "name": "Roundness", "min": 0, "default": 0, "max": 100 },
    { "tag": "wght", "name": "Weight", "min": 400, "default": 400, "max": 700, "map": [[400, 80], [700, 126]] }
  ],
  "targets": {
    "drop_rond": { "output": "OUT/DropRond.ttf", "drop_axes": ["ROND"] },
    "drop_fill": { "output": "OUT/DropFill.ttf", "drop_axes": ["FILL"] }
  }
}"#,
    )
    .expect("write manifest");

    // `M_OFF` sits off surviving point axis `FILL=0`, so dropping `ROND` ignores it and succeeds.
    let built = Compiler::new([manifest_path.clone()])
        .with_options(CompileOptions {
            targets: vec!["drop_rond".to_owned()],
            curve_mode: CurveMode::Fontc,
            ..CompileOptions::default()
        })
        .compile()
        .expect("dropping ROND must ignore master off surviving point axis FILL");
    let fref = FontRef::new(&built[0].bytes).expect("parse ttf");
    assert_eq!(fref.fvar().expect("fvar").axis_count(), 1);
    assert_eq!(
        fref.fvar().expect("fvar").axes().expect("axes")[0]
            .axis_tag()
            .to_string(),
        "wght"
    );

    // Dropping the point axis `FILL` itself still validates `M_OFF` (missing `(0, 100, 126)`).
    let err = Compiler::new([manifest_path])
        .with_options(CompileOptions {
            targets: vec!["drop_fill".to_owned()],
            curve_mode: CurveMode::Fontc,
            ..CompileOptions::default()
        })
        .compile()
        .expect_err("dropping point axis FILL must still require a default master per group");
    assert!(err.to_string().contains("FILL"), "got: {err}");
}
