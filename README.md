# `iconc`

Builds variable icon fonts with [`fontc`](https://github.com/googlefonts/fontc).

`iconc` compiles any number of TrueType fonts from one
[Glyphs](https://glyphsapp.com) source and a JSON manifest. It reads the source
once, and builds the fonts in memory.

`iconc` focuses on building Google-style icon fonts (such as Material Symbols
and Material Icons), where icons are accessed via Private Use Area (PUA)
codepoints and ASCII ligatures (`rlig`). It is not intended for general-purpose
text fonts or arbitrary icon font formats; for general font compilation, use
[`fontc`](https://github.com/googlefonts/fontc) directly.

## Install

```shell
cargo install --git https://github.com/googlefonts/iconc
```

## Quick start

`icons.json` describes two fonts that share the source `Icons.glyphspackage`:

```json
{
  "source": "Icons.glyphspackage",
  "codepoints": "icons.nam",
  "axes": {
    "FILL": { "min": 0, "default": 0, "max": 1, "map": [[0, 0], [1, 100]] },
    "wght": { "min": 100, "default": 400, "max": 700 }
  },
  "rules": {
    "auto": [
      { "if": { "FILL": [0.99, null] }, "variant": "fill" }
    ]
  },
  "aliases": { "house": "home" },
  "targets": {
    "icons": { "output": "Icons[FILL,wght].ttf" },
    "icons-outlined": {
      "output": "IconsOutlined[wght].ttf",
      "family_name": "Icons Outlined",
      "drop_axes": ["FILL"]
    }
  }
}
```

```shell
iconc icons.json                     # Builds both fonts in build/
iconc icons.json -t icons -o fonts   # Builds one of them in fonts/
```

The [example](example) has a complete source.

## Command line

```text
iconc [OPTIONS] <MANIFEST>...

  -t, --target <NAME>       Build only this target. Can be repeated
      --list                List the targets instead of building them
  -o, --output-dir <DIR>    Directory for the fonts [default: build]
  -i, --source <PATH>       Glyphs source to use instead of the one in the manifest
      --codepoints <PATH>   Codepoints file to use instead of the one in the manifest
      --tt-curves <MODE>    How cubic curves become quadratic [default: fontc]
      --parallel-fonts <N>  Number of target fonts to compile in parallel [default: 2]
```

`--tt-curves` is `fontc` or `builtin`:

- `fontc` leaves cubic curves to `fontc`, which uses the cu2qu algorithm.
- `builtin` rounds outlines to whole units first, keeps end tangents, and uses
  fewer points. The curves stay close to those that a source editor converts,
  which helps to move existing fonts to `fontc`.

`--parallel-fonts` controls how many target fonts compile at the same time
(default `2`, must be at least `1`). Two environment variables are useful too:
`RAYON_NUM_THREADS` limits `fontc`'s inner thread pool used while compiling each
font (distinct from `--parallel-fonts`), and `SOURCE_DATE_EPOCH` makes builds
reproducible.

## Glyph names

The names of the glyphs in the source say what they are for:

- `home` is an icon.
- `home.fill` is the variant `fill` of this icon. The manifest decides whether a
  font has it, and when it replaces the icon.
- `_10k` is the icon that people type as `10k`, because glyph names cannot start
  with a digit. The manifest and the codepoints file can use both names.
- Glyphs with a codepoint below `U+0100`, like letters, digits, and the
  underscore, are the characters to type names with.

An icon gets a ligature (`rlig`) if the font has all characters of its name. The
glyph names must be valid in feature code: a digit can be `one`, but not `1`.

## Manifest

Paths are relative to the manifest. Unknown fields are errors.

| Field | |
| :--- | :--- |
| `source` | `.glyphspackage` or `.glyphs` source |
| `codepoints` | [Codepoints file](#codepoints). Icons that it does not list keep the codepoints of the source |
| `unhinted` | Synthesize unhinted `gasp` and `prep` tables when the source has no `gasp` table (default: `true`) |
| [`features`](#features) | OpenType GSUB feature and `languagesystem` tags |
| [`axes`](#axes) | Every axis of the source |
| [`mappings`](#mappings) | Extra masters, derived from the others |
| [`rules`](#rules) | Substitutions that depend on the axes (`rclt`) |
| `aliases` | Other names of icons: `alias → icon`. An icon gets the ligatures and codepoints of its aliases |
| [`targets`](#targets) | The fonts to build |
| [`presets`](#targets) | Glyph filters for targets to share |

### Features

All fields are optional:

```json
"features": {
  "ligatures": "rlig",
  "rules": "rclt",
  "languagesystems": [["DFLT", "dflt"], ["latn", "dflt"]]
}
```

- `ligatures` is the OpenType feature tag for generated icon ligatures (default:
  `rlig`).
- `rules` is the OpenType feature tag for axis-dependent substitution rules
  (default: `rclt`).
- `languagesystems` lists `[script, language]` tag pairs emitted as
  `languagesystem` statements (default: `[["DFLT", "dflt"], ["latn", "dflt"]]`).

### Axes

```json
"wght": {
  "min": 100,
  "default": 400,
  "max": 700,
  "hidden": false,
  "map": [[100, 28], [400, 80], [700, 126]],
  "stat": [
    { "name": "Regular", "value": 400, "linked": 700 },
    { "name": "Bold", "value": 700 }
  ]
}
```

- `min`, `default`, and `max` are in user space, the values that people use.
- `hidden` marks the axis as hidden in `fvar` (default: `false`).
- `map` has the values of the source for them, as `[user, source]` pairs. Leave
  it out if they are the same.
- `stat` has the names of values for the `STAT` table. Each label accepts
  optional `linked` (style-linked value), `elidable` (defaults to whether
  `value` equals the axis `default`), and `older_sibling` (default: `false`).

The source needs a master at the default of all axes. None of its masters can be
outside of `min` and `max`, unless these are the same.

### Mappings

A mapping makes one place in the design space look like another:

```json
"Bold 48pt": {
  "in": { "opsz": 48, "wght": 126 },
  "out": { "wght": 114.5 }
}
```

This adds a master at `in` with the drawing found at `out`. Both use the values
of the source. Axes that `in` leaves out are at their default, and axes that
`out` leaves out are where `in` has them.

### Rules

```json
"rules": {
  "auto": [
    { "if": { "FILL": [0.99, null] }, "variant": "fill" },
    { "if": { "FILL": [null, 0.99] }, "variant": "round", "requires": "round-fill" }
  ],
  "manual": {
    "star with a dot": {
      "if": { "FILL": [0.99, null], "wght": [null, 395] },
      "sub": { "star": "star.dot" }
    }
  }
}
```

A rule applies where all its conditions are true. They are `[min, max]` limits in
user space, and `null` leaves a side open.

- An `auto` rule replaces every icon that has `variant`. The first rule above
  uses `fill`. The second uses `round`, but only for icons that also have
  `round-fill` (`requires`). If several rules match a variant, the first wins.
- A `manual` rule replaces single glyphs. `auto` rules leave its icons alone.

If two rules replace the same icon in the same place, the names of the glyphs
decide which one wins, so it is best to avoid that.

### Targets

| Field | |
| :--- | :--- |
| `output` | Font file, relative to the output directory |
| `family_name` | Replaces the family name of the source |
| `drop_axes` | Axes to leave out. The font looks like the source at their default |
| `glyphs` | Glyph filter, see below |
| `preset` | Name of a filter in `presets` to apply too |

Dropped axes stay at their default. Rules that are false there go away, together
with the variants that only they use. Where a rule is always true, icons take the
drawing of their variant.

A glyph filter selects and renames glyphs. All fields are optional:

| Field | |
| :--- | :--- |
| `exclude_glyphs` | Icons to leave out with all their variants, and aliases to leave out |
| `codepoint_only_aliases` | Aliases that give their icon a codepoint without a ligature |
| `exclude_variants` | Variants to leave out |
| `superseded_variants` | `variant → better variant`. Leaves out the first where an icon has both |
| `promote_variants` | Variants that take the place of their icon. The first that an icon has wins |

Here, `round` stands for the variant `round` and for all that extend it with a
`-`, like `round-fill`. So `"promote_variants": ["round"]` turns `home.round`
into `home`, and `home.round-fill` into `home.fill`.

## Codepoints

A codepoints file is a namelist (`.nam`) with a codepoint and a name in every
line:

```text
# Comments start with # or %%
0xE88A home
0xE951 10k
```

Characters to type with always keep the codepoints of the source.

## Library

```rust
let compiler = iconc::Compiler {
    manifests: vec!["icons.json".into()],
    ..Default::default()
};
for font in compiler.compile()? {
    println!("{}: {} bytes", font.output.display(), font.bytes.len());
}
```

`Compiler` can also read from other file systems (`files`), and parse other
codepoints files (`parse_codepoints`). Command line tools that need this can
wrap `iconc::cli::CliArgs`.

The command line is behind the default feature `cli`. Libraries can turn it off:

```toml
iconc = { git = "https://github.com/googlefonts/iconc", default-features = false }
```

## Limitations

- Components are decomposed. Open paths, and layers that do not belong to one
  master, are left out with a warning.
- All masters of an icon need the same points.
- **Google-style icon-font focus:** Designed for PUA-encoded icon fonts with
  generated `rlig` ASCII ligatures and `rclt` variation rules. Kerning, mark
  anchors, `GDEF` categories, `COLR`/`CPAL`, and custom `.fea` code from the
  Glyphs source are not compiled.
- Vertical metrics and variation sequences (`.uv001`) of the source are not used.
- Fonts are not hinted. By default (`"unhinted": true`), unless the source has
  a `gasp` table, they get unhinted `gasp` and `prep` tables. Set
  `"unhinted": false` to skip synthesizing them.
- A mapping skips icons that are not drawn in all masters it is derived from.

## Development

`./precommit.sh` formats the code, and runs the tests and lints of the
continuous integration. Its arguments go to `cargo`.

To release a version, use
[`cargo-release`](https://github.com/crate-ci/cargo-release):

```shell
cargo release version minor -x   # Or patch, if nothing breaks
# Commit, merge, and update main. Then:
cargo release publish -x
cargo release tag -x
cargo release push -x
```
