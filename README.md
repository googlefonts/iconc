# `iconc`

Builds variable icon fonts with [`fontc`](https://github.com/googlefonts/fontc).

`iconc` compiles any number of TrueType fonts from one
[Glyphs](https://glyphsapp.com) source and a JSON manifest. It reads the source
once, and builds the fonts in memory.

It is made for fonts like
[Material Symbols](https://github.com/google/material-design-icons), whose icons
are used through a codepoint or by typing their name. For text fonts, use
`fontc` itself.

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
      { "if": { "FILL": [99, null] }, "substitutions": { "fill": null } }
    ]
  },
  "aliases": { "house": "home" },
  "targets": {
    "icons": { "output": "Icons[FILL,wght].ttf" },
    "icons-outlined": {
      "output": "IconsOutlined[wght].ttf",
      "family_name": "Icons Outlined",
      "drop_axes": ["FILL"],
      "glyphs": { "exclude_variants": ["fill"] }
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
```

`--tt-curves` is `fontc` or `builtin`:

- `fontc` leaves cubic curves to `fontc`, which uses the cu2qu algorithm.
- `builtin` keeps end tangents and uses fewer points. The curves stay close to
  those that a source editor converts, which helps to move existing fonts to
  `fontc`.

Two environment variables are useful too: `RAYON_NUM_THREADS` limits the threads
of each font, of which two are built at a time. `SOURCE_DATE_EPOCH` makes builds
reproducible.

## Glyph names

The names of the glyphs in the source say what they are for:

- `home` is an icon.
- `home.fill` is the variant `fill` of this icon. The manifest decides whether a
  font has it, and when it replaces the icon.
- `_10k` is the icon that people type as `10k`, because glyph names cannot start
  with a digit.
- Glyphs with a codepoint below `U+0100`, like letters, digits, and the
  underscore, are the characters to type names with.

An icon gets a ligature (`rlig`) if the font has all characters of its name.

## Manifest

Paths are relative to the manifest. Unknown fields are errors.

| Field | |
| :--- | :--- |
| `source` | `.glyphspackage` or `.glyphs` source |
| `codepoints` | [Codepoints file](#codepoints). Icons that it does not list keep the codepoints of the source |
| [`axes`](#axes) | Every axis of the source |
| [`mappings`](#mappings) | Extra masters, derived from the others |
| [`rules`](#rules) | Substitutions that depend on the axes (`rclt`) |
| `aliases` | Other names of icons: `alias → icon`. An icon gets the ligatures and codepoints of its aliases |
| `codepoint_only_aliases` | Aliases without a ligature |
| [`targets`](#targets) | The fonts to build |
| [`presets`](#targets) | Glyph filters for targets to share |

### Axes

```json
"wght": {
  "min": 100,
  "default": 400,
  "max": 700,
  "map": [[100, 28], [400, 80], [700, 126]],
  "stat": [
    { "name": "Regular", "value": 400, "linked": 700 },
    { "name": "Bold", "value": 700 }
  ]
}
```

- `min`, `default`, and `max` are in user space, the values that people use.
- `map` has the values of the source for them, as `[user, source]` pairs. Leave
  it out if they are the same.
- `stat` has the names of values for the `STAT` table. The name of the default
  value is elidable.

The source needs a master at the default of all axes.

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
    { "if": { "FILL": [99, null] }, "substitutions": { "fill": null } },
    { "if": { "FILL": [null, 99] }, "substitutions": { "round": "round-fill" } }
  ],
  "manual": {
    "star with a dot": {
      "if": { "FILL": [99, null], "wght": [null, 80] },
      "sub": { "star": "star.dot" }
    }
  }
}
```

A rule applies where all its conditions are true. They are `[min, max]` values
of the source, and `null` leaves a side open.

- An `auto` rule replaces all icons that have a variant. The first rule above
  uses the variant `fill`. The second one uses `round`, but only for icons that
  have `round-fill` too. If several rules match a variant, the first gets it.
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

A font without an axis does not get the rules that depend on it. It still has
the variants of these rules, so exclude them, like `fill` in the quick start.

A glyph filter selects and renames glyphs. All fields are optional:

| Field | |
| :--- | :--- |
| `exclude_glyphs` | Icons to leave out with all their variants, and aliases to leave out |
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

- Outlines are rounded to whole units. Components are decomposed, and open paths
  are left out.
- All masters of an icon need the same points.
- Feature code, kerning, anchors, color, and vertical metrics of the source are
  not used.
- Fonts are not hinted. Unless the source has a `gasp` table, they get the
  `gasp` and `prep` tables for this.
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
