//! Sources for tests.

use glyphs_reader::Font;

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
