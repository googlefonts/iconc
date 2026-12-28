//! Library entry point.

use crate::codepoints::{CodepointMap, CodepointsParser, parse_nam};
use crate::files::Files;
use crate::ir_source::{IconSource, SharedSource};
use crate::manifest::{Manifest, Target};
use crate::masters::DesignSpace;
use crate::outline::{CurveMode, Outline, has_ignored_parts};
use crate::target::TargetPlan;
use crate::{Error, Result};
use fontdrasil::types::Tag;
use fontdrasil::util::component_cycles;
use glyphs_reader::{FileReader, Font, StdFileReader};
use rayon::ThreadPoolBuilder;
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use write_fonts::FontBuilder;
use write_fonts::read::FontRef;

/// Default number of fonts built concurrently.
///
/// `fontc` uses all cores for most of a font. A second font fills the gaps; more only take memory.
pub(crate) const DEFAULT_PARALLEL_FONTS: usize = 2;

/// `PUSHW 511, SCANCTRL, PUSHB 4, SCANTYPE`: keeps thin strokes from breaking up at small sizes.
/// Same as `gftools fix-nonhinting`.
const UNHINTED_PREP: [u8; 7] = [0xB8, 0x01, 0xFF, 0x85, 0xB0, 0x04, 0x8D];

/// Builds the fonts described by JSON manifests.
///
/// ```no_run
/// # fn main() -> iconc::Result<()> {
/// let compiler = iconc::Compiler {
///     manifests: vec!["icons.json".into()],
///     ..Default::default()
/// };
/// for font in compiler.compile()? {
///     println!("{}: {} bytes", font.output.display(), font.bytes.len());
/// }
/// # Ok(())
/// # }
/// ```
pub struct Compiler<'a> {
    /// Manifests to build. Empty returns an empty list.
    pub manifests: Vec<PathBuf>,
    /// Names of the targets to build, or empty for all.
    pub targets: Vec<String>,
    /// Glyphs source to use instead of the one in the manifest.
    pub source: Option<PathBuf>,
    /// Codepoints to use instead of the file in the manifest.
    pub codepoints: Option<CodepointMap>,
    pub curve_mode: CurveMode,
    /// Number of target fonts to compile in parallel (must be at least 1; default: `2`).
    ///
    /// Distinct from `RAYON_NUM_THREADS`, which limits `fontc`'s inner thread pool used while
    /// compiling each font.
    pub parallel_fonts: usize,
    /// Reads the manifests and everything they refer to.
    pub files: &'a (dyn FileReader + Sync),
    /// Parses the codepoints files of the manifests.
    pub parse_codepoints: &'a CodepointsParser,
}

impl Default for Compiler<'_> {
    fn default() -> Self {
        Self {
            manifests: Vec::new(),
            targets: Vec::new(),
            source: None,
            codepoints: None,
            curve_mode: CurveMode::default(),
            parallel_fonts: DEFAULT_PARALLEL_FONTS,
            files: &StdFileReader,
            parse_codepoints: &parse_nam,
        }
    }
}

/// A target of a manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetInfo {
    pub name: String,
    /// Font file, relative to the output directory.
    pub output: PathBuf,
}

/// A font that was built.
#[derive(Clone, Debug)]
pub struct BuiltFont {
    /// Font file, relative to the output directory.
    pub output: PathBuf,
    pub bytes: Vec<u8>,
}

impl Compiler<'_> {
    /// Lists the targets to build, without reading their sources.
    ///
    /// # Errors
    /// Fails if a manifest cannot be read or is invalid, or if a target does not exist.
    pub fn list_targets(&self) -> Result<Vec<TargetInfo>> {
        Ok((self.load_manifests()?.into_iter())
            .flat_map(|manifest| manifest.targets)
            .map(|(name, target)| TargetInfo {
                name,
                output: target.output,
            })
            .collect())
    }

    /// Builds the targets in memory.
    ///
    /// # Errors
    /// Fails if any target cannot be built.
    pub fn compile(&self) -> Result<Vec<BuiltFont>> {
        if self.parallel_fonts == 0 {
            return Err(Error::InvalidConfig(
                "parallel_fonts must be at least 1".to_owned(),
            ));
        }
        let pool = (ThreadPoolBuilder::new()
            .num_threads(self.parallel_fonts)
            .build())
        .map_err(io::Error::other)?;
        let mut fonts = Vec::new();
        for manifest in self.load_manifests()? {
            let sources = self.load_sources(&manifest)?;
            let targets: Vec<_> = manifest.targets.values().zip(sources).collect();
            let build = || {
                (targets.into_par_iter())
                    .map(|(target, source)| build_font(target, source))
                    .collect::<Result<Vec<_>>>()
            };
            fonts.extend(pool.install(build)?);
        }
        Ok(fonts)
    }

    /// Loads the manifests that have targets to build, with only these targets.
    fn load_manifests(&self) -> Result<Vec<Manifest>> {
        let mut manifests = (self.manifests.iter())
            .map(|path| Manifest::load(path, &Files(self.files)))
            .collect::<Result<Vec<_>>>()?;
        let names: Vec<&String> = manifests.iter().flat_map(|m| m.targets.keys()).collect();
        if let Some(unknown) = self.targets.iter().find(|name| !names.contains(name)) {
            return Err(Error::InvalidConfig(format!(
                "unknown target '{unknown}', expected one of {names:?}"
            )));
        }
        if !self.targets.is_empty() {
            for manifest in &mut manifests {
                manifest
                    .targets
                    .retain(|name, _| self.targets.contains(name));
            }
            manifests.retain(|manifest| !manifest.targets.is_empty());
        }

        let mut outputs = HashSet::new();
        for target in manifests.iter().flat_map(|m| m.targets.values()) {
            if !outputs.insert(&target.output) {
                return Err(Error::InvalidConfig(format!(
                    "more than one target writes {}",
                    target.output.display()
                )));
            }
        }
        if let Some(source) = &self.source {
            let [manifest] = manifests.as_mut_slice() else {
                return Err(Error::InvalidConfig(
                    "another source can only be used with targets of one manifest".to_owned(),
                ));
            };
            manifest.source.clone_from(source);
        }
        Ok(manifests)
    }

    /// Reads the source of a manifest and prepares a font source for each target.
    fn load_sources(&self, manifest: &Manifest) -> Result<Vec<IconSource>> {
        let mut font = load_font(&manifest.source, &Files(self.files))?;
        let space = DesignSpace::new(&font, manifest)?;
        font.default_master_idx = space.default_master;

        let codepoints = match (&self.codepoints, &manifest.codepoints) {
            (Some(codepoints), _) => Cow::Borrowed(codepoints),
            (None, Some(path)) => {
                let text = Files(self.files).read_to_string(path)?;
                Cow::Owned((self.parse_codepoints)(&text, path)?)
            }
            (None, None) => Cow::default(),
        };
        let plans: Vec<_> = (manifest.targets.values())
            .map(|target| TargetPlan::new(&font, &space, manifest, target, &codepoints))
            .collect();
        let drawings: HashSet<usize> = (plans.iter())
            .flat_map(|plan| plan.glyphs.values().map(|glyph| glyph.source))
            .collect();
        let mut ignored: Vec<_> = (drawings.iter())
            .map(|&i| &font.glyphs[&font.glyph_order[i]])
            .filter(|glyph| has_ignored_parts(glyph))
            .map(|glyph| glyph.name.as_str())
            .collect();
        if !ignored.is_empty() {
            ignored.sort_unstable();
            log::warn!("open paths and alternate layers are left out: {ignored:?}");
        }
        let curve_mode = self.curve_mode;
        let outlines = (drawings.into_par_iter())
            .map(|i| {
                let glyph = &font.glyphs[&font.glyph_order[i]];
                Ok((i, Outline::read(&font, glyph, curve_mode)?))
            })
            .collect::<Result<HashMap<_, _>>>()?;
        // They take up a lot of memory, which `fontc` needs.
        font.glyphs.clear();

        let shared = Arc::new(SharedSource {
            font,
            space,
            outlines,
        });
        (manifest.targets.values().zip(plans))
            .map(|(target, plan)| {
                IconSource::new(Arc::clone(&shared), manifest, target, plan)
                    .map_err(|e| fontc_error(target, &e.into()))
            })
            .collect()
    }
}

fn load_font(path: &Path, files: &Files) -> Result<Font> {
    let font = Font::load_with_reader(path, files).map_err(|e| match e {
        glyphs_reader::error::Error::IoError(e) => Error::Io(e),
        e => Error::InvalidSource(format!("{}: {e}", path.display())),
    })?;
    if let Some(name) = component_cycles(&font.glyphs).first() {
        return Err(Error::InvalidSource(format!(
            "'{name}' is a component of itself"
        )));
    }
    Ok(font)
}

fn build_font(target: &Target, source: IconSource) -> Result<BuiltFont> {
    let is_unhinted = source.is_unhinted();
    let mut bytes = fontc::generate_font(Box::new(source), fontc::Options::default())
        .map_err(|e| fontc_error(target, &e))?;
    if is_unhinted {
        let font = FontRef::new(&bytes).map_err(|e| Error::Fontc(e.to_string()))?;
        bytes = FontBuilder::new()
            .add_raw(Tag::new(b"prep"), &UNHINTED_PREP)
            .copy_missing_tables(font)
            .build();
    }
    Ok(BuiltFont {
        output: target.output.clone(),
        bytes,
    })
}

fn fontc_error(target: &Target, error: &fontc::Error) -> Error {
    Error::Fontc(format!(
        "{}: {}",
        target.output.display(),
        error.display_with_causes()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Memory, glyph, manifest_json, source, squares};
    use serde_json::{Value, json};
    use skrifa::instance::Size;
    use skrifa::outline::{DrawSettings, OutlinePen};
    use skrifa::raw::TableProvider;
    use skrifa::raw::tables::stat::{AxisValue, AxisValueTableFlags};
    use skrifa::string::StringId;
    use skrifa::{FontRef, MetadataProvider};

    const HOME: char = '\u{E88A}';

    fn files(changes: Value) -> Memory {
        let glyphs = squares(&["h=h", "o=o", "m=m", "e=e", "home=\u{E88A}", "home.fill"]);
        Memory::new([
            ("icons.json", manifest_json(changes).to_string()),
            ("Icons.glyphs", source(&glyphs)),
        ])
    }

    fn compiler(files: &Memory) -> Compiler<'_> {
        Compiler {
            manifests: vec!["icons.json".into()],
            files,
            ..Compiler::default()
        }
    }

    fn build(changes: Value) -> Vec<BuiltFont> {
        compiler(&files(changes)).compile().unwrap()
    }

    fn name(font: &FontRef, id: StringId) -> String {
        font.localized_strings(id)
            .english_or_first()
            .unwrap()
            .to_string()
    }

    /// The size of the square that is drawn for a character.
    fn size(font: &FontRef, character: char, location: &[(&str, f32)]) -> f32 {
        struct Pen(f32);
        impl OutlinePen for Pen {
            fn move_to(&mut self, x: f32, _: f32) {
                self.0 = self.0.max(x);
            }
            fn line_to(&mut self, x: f32, _: f32) {
                self.0 = self.0.max(x);
            }
            fn quad_to(&mut self, _: f32, _: f32, _: f32, _: f32) {}
            fn curve_to(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32) {}
            fn close(&mut self) {}
        }
        let glyph = font
            .outline_glyphs()
            .get(font.charmap().map(character).unwrap())
            .unwrap();
        let location = font.axes().location(location);
        let mut pen = Pen(0.0);
        glyph
            .draw(
                DrawSettings::unhinted(Size::unscaled(), &location),
                &mut pen,
            )
            .unwrap();
        pen.0
    }

    #[test]
    fn builds_variable_fonts() {
        let fonts = build(json!({
            "mappings": {
                "Bold Filled": { "in": { "FILL": 100, "wght": 700 }, "out": { "FILL": 50 } },
            },
            "rules": { "auto": [{ "if": { "FILL": [0.99, null] }, "variant": "fill" }] },
        }));
        assert_eq!(fonts.len(), 1);
        assert_eq!(fonts[0].output, Path::new("Icons.ttf"));

        let font = FontRef::new(&fonts[0].bytes).unwrap();
        for (location, expected) in [
            (vec![], 100.0),
            (vec![("wght", 700.0)], 200.0),
            (vec![("wght", 550.0)], 150.0),
            (vec![("FILL", 1.0)], 400.0),
            // Without the mapping, this is 500.
            (vec![("FILL", 1.0), ("wght", 700.0)], 350.0),
        ] {
            assert_eq!(size(&font, HOME, &location), expected, "{location:?}");
        }

        let features = font
            .gsub()
            .unwrap()
            .feature_list()
            .unwrap()
            .feature_records();
        for tag in ["rclt", "rlig"] {
            assert!(
                features.iter().any(|feature| feature.feature_tag() == tag),
                "no {tag}"
            );
        }
        for tag in [b"gasp", b"prep"] {
            assert!(font.table_data(Tag::new(tag)).is_some(), "no {tag:?}");
        }

        let labels = font
            .stat()
            .unwrap()
            .offset_to_axis_values()
            .unwrap()
            .unwrap();
        let labels = labels
            .axis_values()
            .iter()
            .map(|label| match label.unwrap() {
                AxisValue::Format1(label) => (label.value().to_f64(), label.flags(), None),
                AxisValue::Format3(label) => {
                    let linked = label.linked_value().to_f64();
                    (label.value().to_f64(), label.flags(), Some(linked))
                }
                _ => panic!("unexpected format"),
            });
        assert_eq!(
            labels.collect::<Vec<_>>(),
            [
                (
                    400.0,
                    AxisValueTableFlags::ELIDABLE_AXIS_VALUE_NAME,
                    Some(700.0)
                ),
                (700.0, AxisValueTableFlags::empty(), None),
            ]
        );
    }

    #[test]
    fn honors_optional_manifest_policies() {
        let fonts = build(json!({
            "unhinted": false,
            "features": {
                "ligatures": "liga",
                "rules": "rvrn",
                "languagesystems": [["DFLT", "dflt"]],
            },
            "axes": {
                "FILL": { "min": 0, "default": 0, "max": 1, "hidden": true, "map": [[0, 0], [1, 100]] },
                "wght": {
                    "min": 400,
                    "default": 400,
                    "max": 700,
                    "stat": [
                        { "name": "Regular", "value": 400, "elidable": false, "older_sibling": true },
                        { "name": "Bold", "value": 700, "elidable": true },
                    ],
                },
            },
            "rules": { "auto": [{ "if": { "FILL": [0.99, null] }, "variant": "fill" }] },
        }));
        let font = FontRef::new(&fonts[0].bytes).unwrap();

        assert!(font.table_data(Tag::new(b"gasp")).is_none());
        assert!(font.table_data(Tag::new(b"prep")).is_none());

        assert!(font.axes().get(0).unwrap().is_hidden());
        assert!(!font.axes().get(1).unwrap().is_hidden());

        let features = font
            .gsub()
            .unwrap()
            .feature_list()
            .unwrap()
            .feature_records();
        for tag in ["liga", "rvrn"] {
            assert!(
                features.iter().any(|feature| feature.feature_tag() == tag),
                "no {tag}"
            );
        }
        for tag in ["rlig", "rclt"] {
            assert!(
                features.iter().all(|feature| feature.feature_tag() != tag),
                "unexpected {tag}"
            );
        }

        let labels = font
            .stat()
            .unwrap()
            .offset_to_axis_values()
            .unwrap()
            .unwrap();
        let flags: Vec<_> = labels
            .axis_values()
            .iter()
            .map(|label| match label.unwrap() {
                AxisValue::Format1(label) => (label.value().to_f64(), label.flags()),
                _ => panic!("unexpected format"),
            })
            .collect();
        assert_eq!(
            flags,
            [
                (400.0, AxisValueTableFlags::OLDER_SIBLING_FONT_ATTRIBUTE),
                (700.0, AxisValueTableFlags::ELIDABLE_AXIS_VALUE_NAME),
            ]
        );
    }

    #[test]
    fn builds_targets_with_other_names_and_fewer_axes() {
        let fonts = build(json!({
            "rules": { "auto": [{ "if": { "FILL": [0.99, null] }, "variant": "fill" }] },
            "targets": {
                "static": { "output": "Static.ttf", "drop_axes": ["FILL", "wght"] },
                "wght": { "output": "a/Wght.ttf", "drop_axes": ["FILL"], "family_name": "Weights" },
            },
        }));
        let outputs: Vec<&Path> = fonts.iter().map(|font| font.output.as_path()).collect();
        assert_eq!(outputs, [Path::new("Static.ttf"), Path::new("a/Wght.ttf")]);
        let [r#static, wght] = [0, 1].map(|i| FontRef::new(&fonts[i].bytes).unwrap());

        let axes = |font: &FontRef| {
            font.axes()
                .iter()
                .map(|a| a.tag().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(axes(&wght), ["wght"]);
        assert!(axes(&r#static).is_empty());
        assert_eq!(size(&wght, HOME, &[("wght", 700.0)]), 200.0);
        assert_eq!(size(&r#static, HOME, &[]), 100.0);
        // `home.fill` was automatically pruned when `FILL` was dropped.
        assert!(
            wght.glyph_names()
                .iter()
                .all(|(_, name)| name != "home.fill")
        );

        let names = |font: &FontRef| {
            [StringId::FAMILY_NAME, StringId::POSTSCRIPT_NAME].map(|id| name(font, id))
        };
        assert_eq!(names(&wght), ["Weights", "Weights-Regular"]);
        assert_eq!(names(&r#static), ["Test Icons", "TestIcons"]);

        // Not the ones that are out of range, on the other axis, or not exported.
        let instances = wght.named_instances().iter();
        let instances: Vec<_> = instances
            .map(|i| name(&wght, i.subfamily_name_id()))
            .collect();
        assert_eq!(instances, ["Regular", "Bold"]);
    }

    #[test]
    fn replaces_family_names_and_ignores_vertical_metrics() {
        let entry = |text| format!("{{ name = \"Name Table Entry\"; value = \"{text}\"; }}");
        let entries = [entry("1; Other"), entry("19; Sample")].join(", ");
        let ascender = |id, value| {
            let parameters = format!("({{ name = vheaVertAscender; value = {value}; }})");
            let id = format!("id = {id};");
            (id.clone(), format!("customParameters = {parameters}; {id}"))
        };
        let family = "familyName =".to_owned();
        let mut text = source(&squares(&["home"]));
        for (old, new) in [
            (
                family.clone(),
                format!("customParameters = ({entries}); {family}"),
            ),
            ascender("regular", 500),
            ascender("bold", 700),
        ] {
            text = text.replace(&old, &new);
        }
        let manifest = json!({
            "targets": { "icons": { "output": "Icons.ttf", "family_name": "New" } },
        });
        let files = Memory::new([
            ("icons.json", manifest_json(manifest).to_string()),
            ("Icons.glyphs", text),
        ]);
        let font = compiler(&files).compile().unwrap().remove(0);
        let font = FontRef::new(&font.bytes).unwrap();
        assert_eq!(name(&font, StringId::FAMILY_NAME), "New");
        assert_eq!(name(&font, StringId::SAMPLE_TEXT), "Sample");
        assert!(font.mvar().is_err());
    }

    #[test]
    fn uses_the_master_at_the_axis_defaults() {
        let fonts = build(json!({ "axes": {
            "FILL": { "min": 0, "default": 0, "max": 1, "map": [[0, 0], [1, 100]] },
            "wght": { "min": 400, "default": 700, "max": 700 },
        } }));
        let font = FontRef::new(&fonts[0].bytes).unwrap();
        assert_eq!(size(&font, HOME, &[]), 200.0);
        assert_eq!(name(&font, StringId::SUBFAMILY_NAME), "Bold");
    }

    #[test]
    fn orders_glyphs_like_the_source() {
        let glyphs = ["b", "home", "a", "new.round", "home.round", "latest.round"];
        let manifest = json!({ "targets": {
            "icons": { "output": "Icons.ttf", "glyphs": { "promote_variants": ["round"] } },
        } });
        let files = Memory::new([
            ("icons.json", manifest_json(manifest).to_string()),
            ("Icons.glyphs", source(&squares(&glyphs))),
        ]);
        let font = compiler(&files).compile().unwrap().remove(0);
        let names = FontRef::new(&font.bytes).unwrap().glyph_names();
        let names: Vec<String> = names.iter().map(|(_, name)| name.to_string()).collect();
        assert_eq!(names, [".notdef", "b", "home", "a", "latest", "new"]);
    }

    #[test]
    fn reads_codepoints() {
        let manifest = json!({ "codepoints": "../lib/icons.nam", "source": "Icons.glyphs" });
        let files = Memory::new([
            ("fonts/icons.json", manifest_json(manifest).to_string()),
            ("fonts/Icons.glyphs", source(&squares(&["home"]))),
            ("lib/icons.nam", "0xE001 home".to_owned()),
        ]);
        let mut compiler = compiler(&files);
        compiler.manifests = vec!["fonts/icons.json".into()];
        let codepoints = |compiler: &Compiler| -> Vec<u32> {
            let font = &compiler.compile().unwrap()[0];
            FontRef::new(&font.bytes)
                .unwrap()
                .charmap()
                .mappings()
                .map(|(c, _)| c)
                .collect()
        };
        assert_eq!(codepoints(&compiler), [0xE001]);

        compiler.codepoints = Some([("home".to_owned(), vec!['\u{E002}'])].into());
        assert_eq!(codepoints(&compiler), [0xE002]);

        compiler.codepoints = None;
        compiler.parse_codepoints = &|_, path| Err(Error::InvalidConfig(format!("bad {path:?}")));
        let error = compiler.compile().unwrap_err();
        assert_eq!(error.to_string(), "bad \"lib/icons.nam\"");
    }

    #[test]
    fn selects_targets() {
        let files = files(json!({
            "targets": { "a": { "output": "A.ttf" }, "b": { "output": "B.ttf" } },
        }));
        let mut compiler = compiler(&files);
        let names = |compiler: &Compiler| -> Vec<String> {
            let targets = compiler.list_targets().unwrap();
            targets.into_iter().map(|target| target.name).collect()
        };
        assert_eq!(names(&compiler), ["a", "b"]);
        compiler.targets = vec!["b".to_owned()];
        assert_eq!(names(&compiler), ["b"]);
        compiler.targets = vec!["c".to_owned()];
        assert_eq!(
            compiler.compile().unwrap_err().to_string(),
            "unknown target 'c', expected one of [\"a\", \"b\"]"
        );
    }

    #[test]
    fn reports_what_is_wrong() {
        let files = files(json!({}));
        let error = |compiler: Compiler| compiler.compile().unwrap_err().to_string();
        let mut twice = compiler(&files);
        twice.manifests.push("icons.json".into());
        assert_eq!(error(twice), "more than one target writes Icons.ttf");

        let mut missing = compiler(&files);
        missing.source = Some("Other.glyphs".into());
        assert_eq!(error(missing), "Other.glyphs: entity not found");

        let endless = [
            glyph("a", 0, ["{ ref = b; }"; 3]),
            glyph("b", 0, ["{ ref = a; }"; 3]),
        ];
        let files = Memory::new([
            ("icons.json", manifest_json(json!({})).to_string()),
            ("Icons.glyphs", source(&endless)),
        ]);
        assert_eq!(error(compiler(&files)), "'a' is a component of itself");
    }

    #[test]
    fn validates_and_uses_parallel_fonts() {
        let files = files(json!({}));
        let mut zero = compiler(&files);
        zero.parallel_fonts = 0;
        assert_eq!(
            zero.compile().unwrap_err().to_string(),
            "parallel_fonts must be at least 1"
        );

        let mut single = compiler(&files);
        single.parallel_fonts = 1;
        assert_eq!(single.compile().unwrap().len(), 1);
    }

    #[test]
    fn rejects_duplicate_codepoints_across_different_glyphs() {
        let glyphs = squares(&["home=\u{E001}", "star=\u{E001}"]);
        let files = Memory::new([
            ("icons.json", manifest_json(json!({})).to_string()),
            ("Icons.glyphs", source(&glyphs)),
        ]);
        let error = compiler(&files).compile().unwrap_err().to_string();
        assert!(error.contains("E001") || error.contains("cmap"), "{error}");
    }
}
