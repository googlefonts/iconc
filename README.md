# `iconc`

Fast, in-memory Rust variable icon font compiler and CLI built on
[`fontc`](https://github.com/googlefonts/fontc).

`iconc` compiles one or more variable TrueType icon fonts (`.ttf`) from a
single Glyphs 3 source (`.glyphspackage` or `.glyphs`) using a declarative JSON
manifest. Within each manifest, the source is parsed and lowered **once** into
memory, shared across every target built from it, and compiled in parallel
without writing intermediate files to disk.

`iconc` focuses on building Google-style icon fonts (such as Material Symbols
and Material Icons), where icons are accessed via Private Use Area (PUA)
codepoints and ASCII ligatures (`rlig`). It is not intended for general-purpose
text fonts or arbitrary icon font formats; for general font compilation, use
[`fontc`](https://github.com/googlefonts/fontc) directly.

## Key Features

- **Single-load multi-target builds:** Build multiple variable fonts (full-axis
  families, axis-dropped subsets, filtered/renamed style variants, and
  `clone_of` family renames) from one `.glyphspackage` or `.glyphs` source.
- **Declarative JSON source manifests:** Define axes (`fvar` + piecewise `avar`
  v1 + native `STAT` labels), multi-axis `mappings`, OpenType `rclt` variation
  rules, `rlig` ligatures, reusable `presets`, and named `targets` in one file.
- **In-memory variation synthesis:** Convert multi-axis coordinate `mappings`
  into synthesized intermediate masters (via `VariationModel`) so output fonts
  remain `avar` v1 compatible.
- **Fast `clone_of` targets:** Emit renamed family variants directly from a
  compiled base font's bytes without re-running `fontc`.
- **Virtual filesystem support:** Embed `iconc` as a pure Rust library (no
  `clap` dependency) with a pluggable `FileProvider` trait and zero-disk
  streaming output (`compile_streaming`).

---

## Installation

### CLI Binary

```bash
cargo install --path .
# or build locally:
cargo build --release --bin iconc
```

### Rust Library (Without CLI / `clap`)

Setting `default-features = false` drops the `cli` feature and `clap`
dependency:

```toml
[dependencies]
# Assumes a published crates.io release; use `path` or `git` before publishing.
iconc = { version = "0.1", default-features = false }
```

---

## Quick Start

1. Create a manifest (`my_icons.json`) referencing your `.glyphspackage` (e.g.
   under `sources/`) and optional `.nam` codepoint list:

```json
{
  "source": "sources/MyIcons.glyphspackage",
  "codepoints": "my_icons.nam",
  "elided_fallback_name": "Regular",
  "axes": [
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
  ],
  "rules": {
    "auto": [
      { "if": { "FILL": [99, null] }, "substitutions": { "fill": null } }
    ]
  },
  "ligatures": {
    "aliases": { "house": "home" }
  },
  "targets": {
    "my-icons": {
      "output": "MyIcons[FILL,wght].ttf"
    },
    "my-icons-outline": {
      "output": "MyIcons[wght].ttf",
      "drop_axes": ["FILL"]
    },
    "my-icons-alt": {
      "output": "AltIcons[FILL,wght].ttf",
      "clone_of": "my-icons",
      "family_name": "Alt Icons"
    }
  }
}
```

2. List declared targets without loading font sources:

```bash
iconc my_icons.json --list
```

3. Build all targets, or select specific target IDs:

```bash
# Build every target in the manifest:
iconc my_icons.json -o out/

# Build only selected target(s) (including standalone clone_of targets):
iconc my_icons.json -t my-icons-alt -o out/
```

See [`example/`](example/README.md) for a minimal runnable example font.

---

## CLI Reference

```text
iconc [OPTIONS] [MANIFEST]...
```

| Flag | Description |
| :--- | :--- |
| `[MANIFEST]...` | One or more JSON source manifest files (0 manifests errors even without `-o`). |
| `-o, --output-dir <DIR>` | Output root directory (required unless `--list`; empty/whitespace-only rejected). |
| `-t, --target <ID>` | Build only the named target ID(s) (repeatable). |
| `--list` | Print all target IDs and output paths (appending `(clone_of: <base>)` for clones) and exit; ignores `-t`, `-o`, `-i`, `--codepoints`, `--tt-curves`, `-j`, and `--parallel-fonts`. |
| `-i, --source <PATH>` | Override the manifest `source` path (`.glyphspackage` or `.glyphs`; single manifest only). |
| `--codepoints <PATH>` | Override the codepoints file path (standard `.nam` by default; accepted with multiple manifests, overriding all). |
| `--tt-curves <MODE>` | Curve mode: `fontc` (default) or `builtin`. |
| `-j, --jobs <N>` | Override Rayon worker thread count (`0` uses Rayon's default). |
| `--parallel-fonts <N>` | Max targets compiled concurrently per source (manifests run sequentially; auto `1..=4`, fallback `3`; `0` clamps to `1`). |
| `-h, --help` | Print CLI help and exit. |
| `-V, --version` | Print version and exit. |

### Examples

```bash
# Build multiple manifests into one output tree:
iconc icons_a.json icons_b.json -o dist/

# Override source and codepoints at invocation time:
iconc my_icons.json --source /path/to/MyIcons.glyphspackage \
  --codepoints /path/to/icons.nam -o dist/

# Use the built-in cubic-to-quadratic converter (for legacy parity):
iconc my_icons.json --tt-curves builtin -o dist/
```

---

## Manifest Schema Reference

Relative paths inside a manifest (`source`, `codepoints`) are resolved relative
to the manifest file's directory; absolute paths are kept (normalized). Empty or
whitespace-only `source` or `codepoints` strings are rejected. Unknown JSON
fields are rejected to catch typos early.

### Top-Level Fields

| Field | Type | Required | Description |
| :--- | :--- | :--- | :--- |
| `source` | string | Yes | `.glyphspackage` directory or `.glyphs` file. |
| `codepoints` | string | No | Path to a `.nam` codepoints file. |
| `elided_fallback_name` | string | No | `STAT` elided fallback name (e.g. `"Regular"`; empty/whitespace-only falls back to omitted). |
| `axes` | array | No | Variable axis definitions (see below). |
| `mappings` | array | No | Multi-axis design-space coordinate remappings. |
| `rules` | object | No | OpenType `rclt` variation rules. |
| `ligatures` | object | No | OpenType `rlig` ligature generation settings. |
| `presets` | map | No | Reusable glyph-projection presets (`name -> obj`). |
| `targets` | map | Yes | Non-empty map of named output targets (`target_id -> object`). |

### `axes[]`

Omitted axes are inferred **per axis** from the Glyphs source with linear ranges
and `default = min` (falling back to `(0, 0, 0)` for any axis where no master
has an entry at that axis index; compilation fails with `NoDefaultMaster` if no
authored or synthesized master sits at the exact combined default location across
all surviving axes). Unknown or duplicate `axes[]` tags are rejected, and output
axis order follows `source.axes`. Each entry defines one variable axis:

```json
{
  "tag": "wght",
  "name": "Weight",
  "min": 100,
  "default": 400,
  "max": 700,
  "map": [[100, 28], [400, 80], [700, 126]],
  "stat": [
    { "name": "Regular", "value": 400, "linked": 700, "elidable": true },
    { "name": "Bold", "value": 700 }
  ]
}
```

- `tag`: 1–4 printable ASCII OpenType axis tag with no leading or internal spaces
  (right-padded with spaces if shorter than 4 bytes).
- `name`: Display name written to `fvar` and `STAT`.
- `min`, `default`, `max`: Axis range in **user space** (finite numbers with
  `min <= default <= max`).
- `map`: Optional `[user_value, design_value]` pairs for piecewise `avar` v1.
  When non-empty, values must be finite, all user values must lie within
  `[min, max]` with explicit entries for `min`, `default`, and `max`, duplicate
  user values must agree, and design values must be monotonic.
- `stat`: Optional `STAT` axis value labels (`name`, user-space `value`, and
  optional `linked`, `elidable` defaulting to `false`). Out-of-range `value`
  labels, out-of-range `linked` values, and `stat` entries on point axes
  (`min == max`) are dropped. `STAT` is always emitted whenever at least one
  variable (non-point) axis survives (required by OpenType); axis value records
  are added for surviving in-range `stat` labels, and `elided_fallback_name` is
  applied whenever set on a font with surviving variable axes.

### `mappings[]`

Multi-axis coordinate remappings in **design space**, keyed by axis tag (1–4
printable ASCII bytes, no leading or internal spaces; duplicate padded tags are
rejected). `name` is optional (defaults to `Synth_{idx}`). `in` and `out` are
required and non-empty, and unknown axis tags are rejected. Omitted `in` axes
default to the axis's default design coordinate; omitted `out` axes inherit from
`in`. Mappings whose `in` matches an existing master or an earlier mapping are
skipped.

```json
{
  "name": "Bold 48pt",
  "in": { "opsz": 48, "wght": 126 },
  "out": { "wght": 114.5 }
}
```

`iconc` synthesizes intermediate masters once (before per-target `drop_axes`)
via `VariationModel` so output fonts remain `avar` v1 compatible.

### `rules`

OpenType `rclt` feature variation rules (applied after `rlig` ligatures):

```json
{
  "manual": [
    {
      "name": "star_alt",
      "if": { "FILL": [99, null], "wght": [null, 80] },
      "sub": { "star": "star.alt" }
    }
  ],
  "auto": [
    {
      "if": { "FILL": [null, 99], "ROND": [75, null] },
      "substitutions": { "round": "round-fill" }
    },
    {
      "if": { "FILL": [99, null] },
      "substitutions": { "fill": null }
    }
  ]
}
```

- Each `if` object must be non-empty and maps an axis tag to `[min, max]` in
  **design space** (`null` means unbounded on that side; `[null, null]` is
  rejected, `min <= max` is enforced, and unknown or duplicate padded axis tags
  are rejected; surviving rules referencing a point axis `min == max` are also
  rejected). `manual[].name` is optional.
- Rules match post-rename export names; substitutions referencing missing or
  excluded glyphs (and resulting empty rules) are dropped.
- `auto` rules match suffixed glyphs (`<base>.<suffix>`) when `<base>` also
  exists in the target. Mapping a suffix to `null` matches unconditionally;
  mapping it to another suffix string requires that `<base>.<required_sibling>`
  also exists. Each suffixed glyph is claimed by the first matching `auto` rule
  (under `drop_axes`, surviving `auto` rules are evaluated before dropped-axis
  `auto` rules so dropped rules cannot steal suffixes).
- Any base glyph targeted by a surviving `manual` rule is excluded from `auto`
  rules so manual overrides never collide with generated rules; pruned `manual`
  rules and rules referencing a dropped axis (stripped unconditionally) do not
  block `auto`.

### `ligatures`

When `"ligatures"` is present (even `{}`), `iconc` generates ligature rules
mapping ASCII alphanumeric glyph names (plus `_` and `-`, e.g. `home` ->
`h o m e`, `arrow_back` -> `a r r o w underscore b a c k`, `arrow-left` ->
`a r r o w hyphen l e f t`) to icon glyphs. Digits auto-select
`digit_zero`..`digit_nine` (when `digit_zero` is present or `zero` is absent) vs
`zero`..`nine`. Utility, dotted, non-ASCII, unmapped-punctuation, and
single-ASCII glyph names (after stripping a single leading `_`, so `_a` and `_`
are excluded too) are excluded. A single leading `_` is stripped on both glyph
names and aliases, leading-digit aliases are normalized (`10k` -> `_10k`), and
duplicate `rlig` rules are deduplicated (the glyph entry wins, then first alias
in order):

- `aliases`: Map of `alias_name -> canonical_glyph_name`. Transitive chains are
  resolved (cycles ignored; an excluded intermediate is dropped before
  resolution so upstream aliases stop at it and do not reach downstream targets).
  Both codepoints (from `.nam`) and ligature sequences for `alias_name` are
  merged onto the canonical glyph unless `alias_name` is excluded by the
  target's `exclude_glyphs` or `exclude` regexes or the resolved canonical glyph
  is absent from the target. (Aliases targeting a suffixed
  glyph still drop their source alias codepoint because suffixed glyphs receive
  empty codepoints when a `.nam` map is supplied.)
- `codepoint_only_aliases`: List of alias names (with the same `10k` <-> `_10k`
  leading-digit normalization) whose codepoints are merged into `cmap` without
  adding a GSUB ligature rule.

### `presets` and `targets`

Each entry in `presets` accepts only `exclude`, `exclude_glyphs`, `rename`, and
`exclude_siblings`. Each target in `targets` is either a **compiled target** or
a **`clone_of` target**:

| Field | Applies To | Description |
| :--- | :--- | :--- |
| `output` | Both | Relative output path under `output_dir` (rejects `.`, `..`, empty segments, trailing `/`, `\`, whitespace-only, absolute paths, duplicates across **all** targets within one manifest, and duplicates across selected targets when combining manifests; `.ttf` extension not enforced). |
| `family_name` | Both | Override family name in OpenType `name` records (**required**, non-empty, and non-whitespace for `clone_of`). |
| `clone_of` | Clone | Base target ID in the same manifest to clone. |
| `preset` | Compiled | Optional preset name from top-level `presets`. |
| `drop_axes` | Compiled | Axis tags pinned to default and removed. |
| `exclude` | Compiled | Unanchored Rust regex list matching glyph names to drop. |
| `exclude_glyphs` | Compiled | Exact base/full glyph (splitting on the first `.` after index 0, so `home` drops `home.*`, `home.alt` drops only `home.alt`, not `home.alt.fill`, and `.notdef` is unsuffixed; leading-digit normalized) or alias names to drop. |
| `rename` | Compiled | Ordered `regex -> replacement` glyph renames. |
| `exclude_siblings` | Compiled | Per-base `{when_present, exclude}` regex rules. |

#### Precedence & Projection Behavior

1. **Presets + target overrides:** `exclude` and `exclude_glyphs` run **before**
   `rename` on source names (`exclude_glyphs` also drops `<name>.*` alternates).
   `exclude`, `exclude_glyphs`, and `exclude_siblings` append target entries
   after preset entries. For `rename`, target entries are evaluated **before**
   preset entries (an identical regex key in the target overrides the preset's)
   so target-specific style swaps win on export-name collisions.
2. **Rename collisions:** All regexes are unanchored Rust `regex`. `rename` uses
   single-match `Regex::replace` (first matching rule wins, no chaining).
   Earlier rules take priority over later rules and over unrenamed glyphs; on a
   same-rule collision, the first glyph in `source.glyph_order` wins.
3. **Conditional sibling exclusion (`exclude_siblings`):** Matches post-rename
   export names and runs sequentially. If a base glyph (`<base>.*`) has any
   surviving alternate matching `when_present`, all alternates of that same base
   matching `exclude` are dropped (unsuffixed `<base>` is never dropped).
4. **Axis dropping (`drop_axes`):** Removes the axis from `fvar`/`STAT`/masters
   (keeping the default coordinate), deduplicates `fvar` named instances, strips
   rules referencing the dropped axis, and omits any unencoded RHS glyph of a
   dropped rule absent from surviving rules (before ligature generation).
   Empty/unknown axis tags and invalid non-empty `axis.map` values are rejected.
   **Every** collapsed remaining-axis master group must contain a master at the
   dropped axis's default design coordinate (within `1e-9`); named instances
   without a default-axis entry keep the first instance in the group.
5. **First-class `clone_of`:** Requires a non-empty, non-whitespace
   `family_name` containing at least one valid PostScript name character;
   chained clones and self-clones are rejected, and `clone_of` cannot be
   combined with `preset` (including `preset: ""`), `drop_axes`, or non-empty
   projection fields (explicit empty JSON arrays/objects like `drop_axes: []`
   are accepted). Clones copy the compiled base target's bytes and rewrite
   family-derived `name` records (`1`, `3`, `4`, `6`, `16`, `21`, `25`) without
   re-running `fontc` (replacing at most one matching base-family occurrence in
   compound IDs `3`, `4`, `6`, `25`—preferring the trailing `;`-delimited
   segment in `3` to preserve a matching vendor ID—and trying single-occurrence
   substring replacement on pure family IDs `1`, `16`, `21` before falling back
   to direct replacement). Selecting only a clone via `-t` compiles the base in
   memory and emits only the clone.

---

## Codepoint Namelist Format (`.nam`)

`iconc` supports standard `.nam` files pairing hex codepoints (`0x`, `0X`, `U+`,
`u+`, or bare hex) with glyph names:

```text
# Full-line or inline comments starting with # or %% are ignored
0xE88A home
0xE951 10k
U+E855 alarm
```

- UTF-16 surrogates (`0xD800..=0xDFFF`) and values `> 0x10FFFF` are rejected.
- Full-line and inline `#` / `%%` comments are stripped, extra whitespace tokens
  after the glyph name are ignored, and incomplete single-token lines are
  rejected.
- Leading-digit names (e.g. `10k`) are normalized to `_10k` to match Glyphs
  naming conventions.
- All single-byte ASCII names (not just `a`..`z`, `0`..`9`) and empty names are
  ignored so ligature input characters keep the source font's native `cmap`
  entries.
- Multiple codepoints per glyph (and alias codepoints merged via
  `ligatures.aliases`) are deduplicated and sorted automatically. Alias
  codepoint merging only runs when a `CodepointMap` is supplied.
- Overrides apply **per glyph**: when a `.nam` file or `CodepointMap` is
  supplied, unlisted unsuffixed glyphs fall back to source `.glyph`/`.glyphs`
  unicodes (checking `export_name` if it has non-empty unicodes, then
  `source_name`), **except** an unsuffixed alias whose codepoint was
  removed/merged via `ligatures.aliases` (which receives empty codepoints).
  Suffixed glyphs (`<base>.<suffix>`, splitting on the first `.` after index 0)
  receive empty codepoints when a `.nam` file or `CodepointMap` is supplied
  (otherwise they retain their source glyph's unicodes).

---

## Rust Library API

The core `iconc` crate exposes a small public API with zero CLI (`clap`)
dependencies when built with `default-features = false`:

- `Compiler` + `CompileOptions`: Load manifests (defaults to
  `&StdFileProvider`), inspect targets (`list_targets`, which ignores
  `options.targets`), plug in custom filesystems (`with_file_provider`) or
  codepoint formats (`with_codepoints_loader`), and compile via
  `compile_streaming`, `compile`, or `compile_to_dir` (`compile` and
  `compile_to_dir` return results sorted by output path).
- `BuiltFont` / `TargetInfo`: Compiled `.ttf` bytes, target `label`, and
  relative `output_path`; and target metadata.
- `FileProvider` / `StdFileProvider`: Pluggable virtual filesystem trait
  (`Send + Sync`).
- `CodepointMap` / `CodepointsLoader`: In-memory codepoint map (`load_nam`,
  `parse_nam`, `insert`) and custom loader alias.
- `CurveMode`: `CurveMode::Builtin` or `CurveMode::Fontc`.
- `iconc::cli` (`CliArgs`, `CodepointsLoader`; behind the default `cli`
  feature): Reusable CLI runner for thin environment-specific wrappers, with
  `CliArgs` methods `parse_args`, `run`, and `run_with_codepoints_loader`.
- `Error` / `Result`: Typed error enum.

```rust
use iconc::{CodepointMap, CompileOptions, Compiler, CurveMode, StdFileProvider};
use std::path::PathBuf;
use std::sync::Arc;

fn main() -> iconc::Result<()> {
    let mut codepoints = CodepointMap::new();
    codepoints.insert("home", 0xE88A)?;

    let opts = CompileOptions {
        targets: vec!["my-icons".to_owned()],
        codepoints: Some(Arc::new(codepoints)),
        curve_mode: CurveMode::Fontc,
        ..CompileOptions::default()
    };

    Compiler::new([PathBuf::from("my_icons.json")])
        .with_options(opts)
        .with_file_provider(&StdFileProvider) // optional: default is &StdFileProvider
        .compile_streaming(|font| {
            // Invoked on the calling thread as each font completes (zero disk writes).
            println!("{}: {} bytes", font.output_path.display(), font.bytes.len());
            Ok(())
        })
}
```

Progress messages are emitted via the `log` crate (`log::info!`), so library
callers control logging through their own subscriber.

---

## Current Scope & Limitations

- **Source format:** Glyphs 3 (`.glyphspackage` directory or `.glyphs` file;
  standard Glyphs 2 files without an explicit `.formatVersion` are also
  accepted, though explicit `.formatVersion = 2;` is rejected by
  `glyphs-reader`). Input outlines are decomposed (components flattened, depth
  cap 16), open paths are dropped, and non-master layers (e.g. bracket layers)
  are skipped during preflight.
- **Google-style icon-font focus:** Designed for PUA-encoded icon fonts with
  generated `rlig` ASCII ligatures and `rclt` variation rules. Kerning, mark
  anchors, `GDEF` categories, `COLR`/`CPAL`, and custom `.fea` code from the
  Glyphs source are not compiled.
- **Non-hinting defaults:** Source `fontinfo.plist` (or `.glyphs`) properties—including
  `licenses` and `designers` (and other standard `name` properties from the
  default locale), `panose`/`openTypeOS2Panose`,
  `isFixedPitch`/`postscriptIsFixedPitch`, `openTypeHeadFlags`,
  `gasp Table`/`GASP Table`, and `meta Table`—are forwarded (`panose` and
  `meta Table` also check the default master, with master overriding font-level).
  When no custom `gasp Table` is set—or it has no valid entries—compiled fonts
  emit non-hinting `gasp` and `prep` tables. `MVAR` is emitted automatically
  whenever `MVAR`-relevant global metrics vary across authored masters
  (synthesized masters are skipped) and variable axes remain.

---

## Development

Run `./precommit.sh` locally to execute the standard checks (runs
`cargo fmt --all` in place, `cargo test --all-targets` with `--all-features` and
`--no-default-features`, `cargo test --doc --all-features`,
`cargo clippy --all-targets` with both `--all-features` and
`--no-default-features` and `-D warnings`, and `cargo doc --all-features
--document-private-items --no-deps` with `RUSTDOCFLAGS="-D warnings"`). Any
extra arguments (e.g. `--offline`) are forwarded to `test`, `clippy`, and `doc`.

---

## Releasing

We use [`cargo-release`](https://github.com/crate-ci/cargo-release) to guide the
release process. Install it with:

```shell
cargo install cargo-release
```

You may also need `pkg-config` installed via your package manager, and either
`jq` or `python3` on `PATH` for the helper scripts to read `cargo metadata`.

> **Note:** `cargo-release` does not support Git's `reftable` ref storage
> (`extensions.refstorage=reftable`). If your clone uses `reftable`, run
> `git refs migrate --ref-format=files` first.

1. Check what has changed since the last release:

   ```shell
   cargo release changes
   ```

2. Choose the new version bump:
   - Before `1.0`, breaking changes bump `minor`, and non-breaking changes bump
     `patch`.
3. Update the crate version with `./resources/scripts/bump-version.sh` (can be
   run from any directory):

   ```shell
   # See usage
   ./resources/scripts/bump-version.sh --help

   # Preview the bump without modifying files (-n is a short alias for --dry-run)
   ./resources/scripts/bump-version.sh --dry-run patch

   # Apply the bump (crate name is optional in this single-crate repo)
   ./resources/scripts/bump-version.sh patch
   # or explicitly:
   ./resources/scripts/bump-version.sh iconc patch
   ```

4. Commit the version bump to a new branch, get the PR approved and merged, and
   switch to the up-to-date `main` branch.
5. Publish, tag, and push using `./resources/scripts/release.sh` (can be run
   from any directory; you will be prompted to confirm each step). Like
   `bump-version.sh`, the crate name may be omitted (defaults to `--workspace`)
   and `-n` is a short alias for `--dry-run`:

   ```shell
   # Dry-run publish only (skips and prints the tag/push commands)
   ./resources/scripts/release.sh --dry-run iconc

   # Publish to crates.io, create the git tag, and push to the configured remote (main branch only)
   ./resources/scripts/release.sh
   # or explicitly:
   ./resources/scripts/release.sh iconc
   ```

6. Create a GitHub Release for the newly pushed tag.
