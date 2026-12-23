//! Sources, manifests, and files for tests.

use crate::manifest::Manifest;
use glyphs_reader::{FileReader, Font};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

/// A Glyphs source with masters at the default, at `wght` 700, and at `FILL` 100.
pub(crate) fn source(glyphs: &[String]) -> String {
    format!(
        "{{
.formatVersion = 3;
axes = ({{ name = Fill; tag = FILL; }}, {{ name = Weight; tag = wght; }});
familyName = \"Test Icons\";
fontMaster = (
{{ axesValues = (0, 400); id = regular; name = Regular; }},
{{ axesValues = (0, 700); id = bold; name = Bold; }},
{{ axesValues = (100, 400); id = filled; name = Filled; }}
);
glyphs = ({});
instances = (
{{ axesValues = (0, 400); name = Regular; }},
{{ axesValues = (0, 700); name = Bold; }},
{{ axesValues = (0, 900); name = Black; }},
{{ axesValues = (100, 400); name = Filled; }},
{{ axesValues = (0, 500); exports = 0; name = Medium; }},
{{ name = Variable; type = variable; }}
);
properties = ({{ key = postscriptFontName; value = TestIcons; }});
unitsPerEm = 960;
}}",
        glyphs.join(",\n")
    )
}

/// A glyph with these shapes in the masters of [`source`]. `home=x` maps the glyph `home` to `x`.
pub(crate) fn glyph(name: &str, width: u32, shapes: [&str; 3]) -> String {
    let (name, codepoint) = name.split_once('=').unwrap_or((name, ""));
    let unicode: String = (codepoint.chars())
        .map(|c| format!("unicode = {};", u32::from(c)))
        .collect();
    let layers = ["regular", "bold", "filled"]
        .iter()
        .zip(shapes)
        .map(|(master, shapes)| {
            format!("{{ layerId = {master}; width = {width}; shapes = ({shapes}); }}")
        });
    let layers: Vec<String> = layers.collect();
    format!(
        "{{ glyphname = \"{name}\"; {unicode} layers = ({}); }}",
        layers.join(",")
    )
}

/// Glyphs drawn as squares of 100, 200, and 400 units. Their widths count up from 1000, which
/// tells which drawing a glyph has.
pub(crate) fn squares(names: &[&str]) -> Vec<String> {
    let square = |size| {
        closed(&format!(
            "(0,0,l),({size},0,l),({size},{size},l),(0,{size},l)"
        ))
    };
    let shapes = [100, 200, 400].map(square);
    let shapes = [0, 1, 2].map(|i| shapes[i].as_str());
    (1000..)
        .zip(names)
        .map(|(width, name)| glyph(name, width, shapes))
        .collect()
}

/// A closed contour.
pub(crate) fn closed(nodes: &str) -> String {
    format!("{{ closed = 1; nodes = ({nodes}); }}")
}

pub(crate) fn font(glyphs: &[String]) -> Font {
    Font::load_from_string(&source(glyphs)).unwrap()
}

/// A manifest for [`source`] that builds `icons`, with some fields set to something else.
pub(crate) fn manifest_json(changes: Value) -> Value {
    let mut manifest = json!({
        "source": "Icons.glyphs",
        "axes": {
            "FILL": { "min": 0, "default": 0, "max": 1, "map": [[0, 0], [1, 100]] },
            "wght": {
                "min": 400,
                "default": 400,
                "max": 700,
                "stat": [
                    { "name": "Regular", "value": 400, "linked": 700 },
                    { "name": "Bold", "value": 700 },
                ],
            },
        },
        "targets": { "icons": { "output": "Icons.ttf" } },
    });
    let Value::Object(changes) = changes else {
        panic!("expected an object, got {changes}");
    };
    manifest.as_object_mut().unwrap().extend(changes);
    manifest
}

pub(crate) fn manifest(changes: Value) -> Manifest {
    serde_json::from_value(manifest_json(changes)).unwrap()
}

/// Files in memory, by path.
pub(crate) struct Memory(BTreeMap<PathBuf, String>);

impl Memory {
    pub(crate) fn new<const N: usize>(files: [(&str, String); N]) -> Self {
        Self(files.map(|(path, text)| (path.into(), text)).into())
    }
}

impl FileReader for Memory {
    fn is_dir(&self, path: &Path) -> bool {
        self.exists(path) && !self.0.contains_key(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.0.keys().any(|file| file.starts_with(path))
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.0
            .get(path)
            .cloned()
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn read_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        Ok(self
            .0
            .keys()
            .filter(|file| file.parent() == Some(dir))
            .cloned()
            .collect())
    }
}
