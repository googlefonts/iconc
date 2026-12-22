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
| `--list` | Print all target IDs and output paths (appending `(clone_of: <base>)` for clones) and exit. Once `clap` parses arguments (it still rejects empty `""` for `[MANIFEST]`, `-o`, `-i`, and `--codepoints`, and invalid values for `--tt-curves`, `-j`, and `--parallel-fonts`), `--list` ignores `-t`, `-o`, `-i`, `--codepoints`, `--tt-curves`, `-j`, and `--parallel-fonts`. |
| `-i, --source <PATH>` | Override the manifest `source` path (`.glyphspackage` or `.glyphs`; single manifest only; empty/whitespace-only rejected). |
| `--codepoints <PATH>` | Override the codepoints file path (standard `.nam` by default; accepted with multiple manifests, overriding all; empty/whitespace-only rejected). |
| `--tt-curves <MODE>` | Curve mode: `fontc` (default) or `builtin` (ASCII case-insensitive). |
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
whitespace-only `source` or `codepoints` strings are rejected, and unknown JSON
fields are rejected to catch typos early. JSON schema, `source`/`codepoints`,
and `targets` (including `output`, `clone_of`, and `preset` references) are
validated on load; semantic validation of `axes[]`, `mappings[]`, `rules`,
`drop_axes`, and projection regexes is deferred until a manifest has at least
one selected target compiled (so `--list`, `Compiler::list_targets`, and
unselected manifests skip those checks).

### Top-Level Fields

| Field | Type | Required | Description |
| :--- | :--- | :--- | :--- |
| `source` | string | Yes | `.glyphspackage` directory or `.glyphs` file. |
| `codepoints` | string | No | Path to a `.nam` codepoints file. |
| `elided_fallback_name` | string | No | `STAT` elided fallback name (e.g. `"Regular"`; trimmed, empty/whitespace-only falls back to omitted). |
| `axes` | array | No | Variable axis definitions (see below). |
| `mappings` | array | No | Multi-axis design-space coordinate remappings. |
| `rules` | object | No | OpenType `rclt` variation rules. |
| `ligatures` | object | No | OpenType `rlig` ligature generation settings. |
| `presets` | map | No | Reusable glyph-projection presets (`name -> obj`). |
| `targets` | map | Yes | Non-empty map of named output targets (`target_id -> object`). |

### `axes[]`

Omitted axes are inferred **per axis** from the Glyphs source with linear ranges
and `default = min`, treating missing trailing `axesValues` entries on a master
as `0.0` (falling back to `(0, 0, 0)` only when no finite master values exist,
e.g. zero masters), and undergo the same validation as configured `axes[]`
(valid tag, non-empty/non-whitespace `name`, and `Fixed` 16.16 bounds). For
surviving point axes (`min == max`), masters (authored or synthesized) whose
coordinate differs from the axis's exact default design coordinate are filtered
out after synthesis (both before per-target `drop_axes` on other
axes and when building IR sources). Compilation requires an **authored** master
(not synthesized) at the exact combined default design location across all
surviving axes, or fails with `Error::Fontc` (reporting `No default master`).
Unknown or duplicate padded `axes[]` tags and duplicate padded `source.axes`
tags are rejected, and output axis order follows `source.axes`. Each entry
defines one variable axis:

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
- `name`: Non-empty, non-whitespace display name written to `fvar` and `STAT`.
- `min`, `default`, `max`: Axis range in **user space** (finite numbers within
  the OpenType `Fixed` 16.16 range `[-32768, 32767.99998474121]`, with
  `min <= default <= max`).
- `map`: Optional `[user_value, design_value]` pairs for piecewise `avar` v1.
  When non-empty, values must be finite, all user values must lie within
  `[min, max]` with explicit entries for `min`, `default`, and `max`, duplicate
  user values must agree, design values must be monotonic, and endpoints must be
  distinct from `default` (`design(min) != design(default)` when
  `min < default`, `design(max) != design(default)` when `default < max`;
  single-entry point-axis maps and flat interior segments remain valid). `avar`
  is omitted entirely when all surviving axes normalize to identity.
- `stat`: Optional `STAT` axis value labels (non-empty, non-whitespace `name`,
  user-space `value`, and optional `linked != value` and `elidable` defaulting
  to `false`; validated even for entries later dropped). Out-of-range `value`
  labels, out-of-range `linked` values, and `stat` entries on point axes
  (`min == max`) are dropped. `STAT` is always emitted whenever at least one
  variable (non-point) axis survives (required by OpenType); axis value records
  are added for surviving in-range `stat` labels, and `elided_fallback_name` is
  applied whenever set on a font with surviving variable axes.

### `mappings[]`

Multi-axis coordinate remappings in **design space**, keyed by axis tag (1–4
printable ASCII bytes, no leading or internal spaces; duplicate padded tags are
rejected). `name` is optional, trimmed when non-empty, and defaults (including
empty/whitespace-only values) to `Synth_{idx}` (0-based pre-skip index). `in`
and `out` are required and non-empty, and unknown axis tags are rejected.
Omitted `in` axes default to the axis's default design coordinate; omitted `out`
axes inherit from `in`. Mappings whose `in` matches an existing master or an
earlier mapping within `1e-9` per axis in design space are skipped (and matching
`out` locations reuse the same synthesized sample).

```json
{
  "name": "Bold 48pt",
  "in": { "opsz": 48, "wght": 126 },
  "out": { "wght": 114.5 }
}
```

`iconc` synthesizes intermediate masters once (before per-target `drop_axes`)
via `VariationModel` so output fonts remain `avar` v1 compatible. When more than
one unique source location remains, synthesis requires a source master at the
exact default location, failing with `Error::Synth` if none exists or if no
source master supports a target location.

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
  rejected). Explicit `if` bounds are clamped to each axis's design range
  (preserving open-ended `null` sides), and any rule with a wholly out-of-range
  condition (empty after clamping) is dropped (unknown axis tags are still
  rejected even when an earlier condition is empty). This runs during target
  preparation—before `manual`-to-`auto` blocking, `auto` suffix claiming,
  `drop_axes` orphan pruning, and surviving point-axis validation—as well as
  during IR conversion. `manual[].name` is optional.
- Rules match post-rename export names; substitutions referencing missing or
  excluded glyphs (and resulting empty rules) are dropped.
- `auto` rules match suffixed glyphs (`<base>.<suffix>`) when `<base>` also
  exists in the target. Mapping a suffix to `null` matches unconditionally;
  mapping it to another suffix string requires that `<base>.<required_sibling>`
  also exists. Each suffixed glyph is claimed by the first matching `auto` rule
  (under `drop_axes`, surviving `auto` rules are evaluated before dropped-axis
  `auto` rules so dropped rules cannot steal suffixes).
- Any unsuffixed base glyph matching the exact literal LHS of a surviving
  `manual` rule is excluded from `auto` rules so manual overrides never collide
  with generated rules (a suffixed `manual` LHS such as `star.fill -> star.alt`
  does not exclude `star` from `auto`). Pruned `manual` rules (including wholly
  out-of-range rules) and rules referencing a dropped axis (stripped
  unconditionally) do not block `auto`.

### `ligatures`

When `"ligatures"` is present (even `{}`), `iconc` generates ligature rules
mapping ASCII alphanumeric glyph names (plus `_` and `-`, e.g. `home` ->
`h o m e`, `arrow_back` -> `a r r o w underscore b a c k`, `arrow-left` ->
`a r r o w hyphen l e f t`) to icon glyphs. Digits auto-select
`digit_zero`..`digit_nine` (when `digit_zero` is present or `zero` is absent) vs
`zero`..`nine`. Utility glyphs (`space`, `uni00A0`, `uni000A`, `period`, `CR`,
`underscore`, `hyphen`), active digit glyphs, dotted, non-ASCII,
unmapped-punctuation, and single-ASCII names (after stripping a single leading
`_`, so `_a` and `_` are excluded too) are excluded from ligatures for **both**
glyphs and aliases (the utility and digit-glyph checks inspect the unstripped
name, so e.g. `_space` and `_zero` remain eligible). A single leading `_` is
stripped when expanding both glyph names and aliases. `rlig` also skips any rule
whose target glyph name cannot be represented as a single `fea-rs` glyph-name
token (must be `.notdef`/`.null`, or start with an ASCII letter or `_` followed
only by ASCII alphanumerics or `._-:^|~`; e.g. leading digits like `10k` or
`10k.fill`, leading `-` like `-ab`, and `*`/`+` are skipped). Duplicate `rlig`
token sequences are deduplicated with glyphs winning over aliases (first in
`source.glyph_order` on a glyph-vs-glyph collision, e.g. `home` vs `_home`),
then first alias in manifest order:

- `aliases`: Map of `alias_name -> canonical_glyph_name`. Empty and single-byte
  ASCII alias **keys** (including `"0"`..`"9"`) are ignored (they are not
  normalized to `"_0"`..`"_9"`, do not merge or remove `.nam` codepoints, and
  are not traversed by alias chains). Remaining keys and all target values
  normalize leading digits (`10k` -> `_10k`); after dropping excluded aliases,
  on a `10k`/`_10k` key collision the first entry wins before checking target
  existence or cycles. Normalized leading-digit targets match exported `_10k` by
  exact name (unprefixed quoted `10k` is skipped for normalized `.nam`/alias
  matching and retains its own source Unicode or stays unencoded without
  colliding with `_10k`). Transitive chains are resolved (cycles ignored; an
  excluded intermediate is dropped before resolution so upstream aliases stop at
  it and do not reach downstream targets). Both codepoints (from `.nam`) and
  eligible ligature sequences for `alias_name` are merged onto the canonical
  glyph (ineligible alias names still merge `.nam` codepoints unless empty or
  single-byte ASCII) unless `alias_name` is excluded by `exclude_glyphs` or
  `exclude` regexes—note `exclude` regexes test aliases against both raw and
  `10k` <-> `_10k` forms (without cross-matching single-byte ASCII digits
  `"0"`..`"9"` <-> `"_0"`..`"_9"`), unlike glyphs—or the resolved canonical
  glyph is absent from the target:
  - Single-byte ASCII canonical targets (e.g. `old_a -> a`) skip codepoint
    merging and removal while still emitting ligatures when eligible (a single
    ASCII digit like `1` normalizes to `_1` and matches only `_1`, not literal
    `1`).
  - Aliases targeting a surviving suffixed glyph still drop their source alias
    codepoint because suffixed glyphs receive empty codepoints when a `.nam` map
    is supplied.
  - Under `drop_axes`, orphan pruning runs before alias codepoint merging, so
    aliases targeting pruned orphans neither keep unencoded orphan RHS glyphs
    alive nor lose their own `.nam` codepoints.
  - Merging onto an unlisted unsuffixed canonical glyph retains its source
    Unicode(s) alongside the merged alias codepoint(s) (deduplicated).
- `codepoint_only_aliases`: List of alias names (with the same `10k` <-> `_10k`
  leading-digit normalization) whose codepoints are merged into `cmap` without
  adding a GSUB ligature rule.

### `presets` and `targets`

Each entry in `presets` accepts only `exclude`, `exclude_glyphs`, `rename`, and
`exclude_siblings`. Each target in `targets` (keyed by a non-empty, non-whitespace ID) is either a
**compiled target** or a **`clone_of` target**:

| Field | Applies To | Description |
| :--- | :--- | :--- |
| `output` | Both | Relative output path under `output_dir` (rejects `.`, `..`, empty or whitespace-only segments, trailing `/`, `\`, NUL bytes, whitespace-only strings, absolute paths, duplicates across **all** targets within one manifest, and duplicates across selected targets when combining manifests; `.ttf` extension not enforced). |
| `family_name` | Both | Override family name in OpenType `name` records (trimmed for both; compiled targets silently treat empty/whitespace-only as omitted; **required**, non-empty, non-whitespace, and containing at least one valid PostScript name character for `clone_of`). |
| `clone_of` | Clone | Base target ID in the same manifest to clone. |
| `preset` | Compiled | Optional preset name from top-level `presets`. |
| `drop_axes` | Compiled | Axis tags pinned to default and removed (validated without trimming; duplicate padded tags rejected). |
| `exclude` | Compiled | Unanchored Rust regex list matching raw source glyph names and `ligatures.aliases` (raw plus `10k` <-> `_10k` forms, without cross-matching single-byte ASCII digits `"0"`..`"9"` <-> `"_0"`..`"_9"`) to drop. |
| `exclude_glyphs` | Compiled | Exact base/full glyph (splitting on the first `.` after index 0, so `home` drops `home.*`, `home.alt` drops only `home.alt` rather than `home.alt.fill`, `.notdef` is unsuffixed, and `.notdef.alt` has base `.notdef`) or alias names to drop; leading-digit normalized (`10k` <-> `_10k`) on each checked name (raw full glyph name, split glyph base, or alias name), without cross-matching single-byte ASCII digits `"0"`..`"9"` <-> `"_0"`..`"_9"` (so `1` does not drop `_1`, `_1.*`, or alias `_1`, and `_1` does not drop `1` or `1.*`, while suffixed names like `1.fill` <-> `_1.fill` still cross-match). |
| `rename` | Compiled | Ordered `regex -> replacement` glyph renames (rejects any matching rule producing `""`). |
| `exclude_siblings` | Compiled | Per-base `{when_present, exclude}` regex rules. |

#### Precedence & Projection Behavior

1. **Presets + target overrides:** `exclude` and `exclude_glyphs` run **before**
   `rename` on raw source glyph names (`exclude_glyphs` also drops `<name>.*`
   alternates; `exclude` regexes also filter `ligatures.aliases` using both raw
   and `10k` <-> `_10k` forms—without cross-matching single-byte ASCII digits
   `"0"`..`"9"` <-> `"_0"`..`"_9"`—whereas glyphs are matched raw). `exclude`,
   `exclude_glyphs`, and `exclude_siblings` append target entries after preset
   entries. For `rename`, target entries are evaluated **before** preset entries
   (an identical regex key in the target overrides the preset's) so
   target-specific style swaps win on export-name collisions.
2. **Rename collisions:** All regexes are unanchored Rust `regex`. `rename` uses
   single-match `Regex::replace` (first matching rule wins, no chaining) and
   rejects any matching rule that produces an empty export name `""`. Earlier
   rules take priority over later rules and over unrenamed glyphs; on a
   same-rule collision, the first glyph in `source.glyph_order` wins.
3. **Conditional sibling exclusion (`exclude_siblings`):** Matches post-rename
   export names and runs sequentially. If a base glyph (`<base>.*`) has any
   surviving alternate matching `when_present`, all alternates of that same base
   matching `exclude` are dropped (unsuffixed `<base>` is never dropped).
4. **Axis dropping (`drop_axes`):** Removes all requested axes simultaneously in
   one order-independent pass from `fvar`/`STAT`/masters, deduplicates `fvar`
   named instances, strips rules referencing any dropped axis, and omits any
   unencoded RHS glyph of a dropped rule absent from surviving rules (before
   alias codepoint merging and ligature generation, so aliases targeting pruned
   orphans neither keep unencoded RHS glyphs alive nor lose their own `.nam`
   codepoints). Tags are validated without trimming; empty/unknown tags,
   duplicate padded tags (e.g. `["ab", "ab  "]`), and invalid non-empty
   `axis.map` values are rejected. Masters off any **surviving** point axis
   (`min == max`, exact design coordinate) are filtered out after synthesis and
   before grouping (dropped point axes themselves remain checked by `drop_axes`).
   Masters and named instances are grouped by their **final** surviving axes'
   exact design coordinates; within each group, exact matches (`==`) on every
   dropped axis's default design coordinate are preferred over near matches
   (`<= 1e-9`), breaking ties by first-seen index. **Every** collapsed master
   group must contain such a default master, while named instances without a
   full-default entry keep the first instance in the group. Surviving entries
   are emitted in ascending order of each chosen entry's original index.
5. **First-class `clone_of`:** Requires a non-empty, non-whitespace
   `family_name` (trimmed) containing at least one valid PostScript name
   character, validated upfront during manifest loading (so `--list`,
   `list_targets`, and unselected clones also fail). Chained clones and
   self-clones are rejected, and `clone_of` cannot be combined with `preset`
   (including `preset: ""`), `drop_axes`, or non-empty projection fields
   (explicit empty JSON arrays/objects like `drop_axes: []` are accepted).
   Clones copy the compiled base target's bytes and rewrite family-derived
   `name` records (`1`, `3`, `4`, `6`, `16`, `21`, `25`) without re-running
   `fontc` (reading the base family name from non-blank `TYPOGRAPHIC_FAMILY_NAME`
   ID `16` when present, falling back to `FAMILY_NAME` ID `1`), validating every `name` record's encoding and encoded byte length
   before serialization (failing with `Error::FontTable` on non-MacRoman
   characters in MacRoman `(1, 0)` records, unsupported
   `(platform_id, encoding_id)` encodings, or any record exceeding 65,535
   encoded bytes):
   - ID `3` (`UNIQUE_ID`) restricts replacement to the trailing `;`-delimited
     segment when `;` is present (never overwriting a matching vendor ID or
     version prefix), selects the rightmost match by end offset across the
     sanitized base PostScript name and raw base family name (breaking same
     end-offset ties in favor of the longer match, preferring the PostScript
     substitution if still tied), and otherwise prefixes the sanitized
     PostScript name when the base family has no valid PostScript characters and
     the segment is empty or starts with `-`.
   - PostScript IDs `6` and `25` pick the earliest match across the sanitized
     base PostScript name and raw base family name (breaking same-offset ties in
     favor of the longer match), replacing at most one occurrence with the
     sanitized PostScript name—never raw `family_name`—or prefixing it when the
     base PostScript name is empty and the record is empty or starts with `-`
     (leaving other non-empty records unchanged).
   - IDs `1`, `4`, `16`, `21` try replacing at most one occurrence of the raw
     base family name (with `family_name`), then the sanitized base PostScript
     name (with the sanitized new PostScript name); if neither replaces and the
     raw base family name is absent, pure family IDs (`1`, `16`, `21`) fall back
     to direct replacement with `family_name`.

   Selecting only a clone via `-t` compiles the base in memory and emits only
   the clone.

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
  naming conventions (on `.nam`/`CodepointMap::insert` and
  `CodepointMap::get`/`contains_key`, while empty and single-byte ASCII names
  remain ignored). Projected glyph names in targets match stored `.nam`, alias,
  and `removed_aliases` keys by exact name (`_10k`), so unprefixed quoted `10k`
  retains its own source Unicode (or stays unencoded) and never collides with
  `_10k`.
- All single-byte ASCII names (not just `a`..`z`, `0`..`9`) and empty names are
  ignored so ligature input characters keep the source font's native `cmap`
  entries.
- Multiple codepoints per glyph (and alias codepoints merged via
  `ligatures.aliases`) are deduplicated and sorted automatically. Alias
  codepoint merging only runs when a `CodepointMap` is supplied.
- Overrides apply **per glyph**: unsuffixed glyphs not present in a supplied
  `.nam`/`CodepointMap`—and all unsuffixed glyphs when none is supplied—fall
  back to source `.glyph`/`.glyphs` unicodes (checking `export_name` if it has
  non-empty unicodes, then `source_name`). Explicitly listed canonical glyphs
  override source unicodes; unlisted unsuffixed canonical glyphs that receive
  merged `.nam` alias codepoints retain their source unicodes alongside the
  merged codepoints (deduplicated). An unsuffixed alias whose codepoint was
  removed/merged via `ligatures.aliases` receives empty codepoints (aliases
  targeting pruned `drop_axes` orphans are not removed because orphan pruning
  runs first). Suffixed glyphs (`<base>.<suffix>`, splitting on the first `.`
  after index 0, so `.notdef` is unsuffixed and `.notdef.alt` is suffixed)
  receive empty codepoints when a `.nam` file or `CodepointMap` is supplied
  (otherwise they retain their `source_name` glyph's unicodes).

---

## Rust Library API

The core `iconc` crate exposes a small public API with zero CLI (`clap`)
dependencies when built with `default-features = false`:

- `Compiler` + `CompileOptions`: Load manifests (defaults to
  `&StdFileProvider`), inspect targets (`list_targets`, which ignores
  `options.targets` and `options.codepoints_path`—including blank paths—while
  still validating and applying `options.source` to `TargetInfo.source`), plug
  in custom filesystems (`with_file_provider`) or codepoint formats
  (`with_codepoints_loader`), and compile via `compile_streaming`, `compile`, or
  `compile_to_dir` (`compile` and `compile_to_dir` return results sorted by
  output path).
- `BuiltFont` / `TargetInfo`: Compiled `.ttf` bytes, target `label`, and
  relative `output_path`; and target metadata.
- `FileProvider` / `StdFileProvider`: Pluggable virtual filesystem trait
  (`Send + Sync`).
- `CodepointMap` / `CodepointsLoader`: In-memory codepoint map (`load_nam`,
  `parse_nam`, `insert`, `get`, `contains_key`; normalizes leading digits
  `10k` -> `_10k` and ignores empty/single-byte ASCII names) and custom loader
  alias.
- `CurveMode`: `CurveMode::Builtin` or `CurveMode::Fontc`.
- `iconc::cli` (`CliArgs`, `CodepointsLoader`; behind the default `cli`
  feature): Reusable CLI runner for thin environment-specific wrappers, with
  `CliArgs` methods `parse_args`, `run`, and `run_with_codepoints_loader` (when
  `--jobs` > 0 and `--list` is not set, Rayon's global thread pool is
  initialized only after checking that manifests are provided,
  `-o`/`--codepoints`/`-i` are non-blank, and `-i` is not combined with multiple
  manifests).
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
- **Non-hinting defaults & metadata:** Source `fontinfo.plist` (or `.glyphs`)
  metadata and global metrics are delegated to `glyphs2fontir` (so defaults
  match `fontc`/`glyphsLib`):
  - **Names:** Standard `name` properties (except `postscriptFullName` / ID `4`
    and `compatibleFullNames` / ID `18`) are forwarded—including localized names
    when using the source's own family name, default master, and non-blank
    `vendorID` (overriding `family_name`, selecting another default master, or
    using a blank `vendorID` uses default-locale properties only).
  - **Embedding (`OS/2.fsType`):** Defaults to `8` (Editable embedding) when
    omitted, matching `fontc`/`glyphsLib`; set font-level `fsType = ()` (empty
    array of bit indices) for `0` (Installable embedding).
  - **Misc parameters:** `panose`/`openTypeOS2Panose` and `meta Table` check an
    active matching `Variable` export instance first, then the default authored
    master, then font level. `isFixedPitch`/`postscriptIsFixedPitch`, `date`
    (to `head.created`), `Has WWS Names` / master-name style flags, and
    `vendorID` (truncated to 4 bytes with a warning if longer) are forwarded.
    `openTypeHeadFlags` ignores bit indices outside `0..16`. Unused
    `com.github.googlei18n.ufo2ft.featureWriters` `userData` and raw source
    `.uvNNN` Unicode variation sequences are ignored/cleared.
  - **Metrics & `MVAR`:** Master global metrics fall back to font-level custom
    parameters and `glyphsLib` defaults (e.g. `underlinePosition = -100`,
    `underlineThickness = 50`), and include `openTypeHheaCaretSlope{Rise,Run}`
    and `openTypeHheaCaretOffset`. Vertical tables (`vhea`/`vmtx`/`VVAR`) and
    vertical `MVAR` deltas remain disabled; `MVAR` is emitted automatically
    whenever horizontal/other `MVAR`-relevant global metrics vary across
    authored masters (synthesized masters are skipped) and variable axes remain.
  - **`gasp` and `prep`:** `gasp Table`/`GASP Table` entries are validated
    strictly (valid OpenType `0x0000` is preserved; out-of-range PPEM values or
    negative/reserved behavior bits are ignored). When no valid entry remains,
    compiled fonts emit non-hinting `gasp` (`0xFFFF -> 0x000F`) and `prep`
    tables.

---

## Development

Run `./precommit.sh` locally to execute the standard checks (runs
`cargo fmt --all` in place, `cargo test --all-targets` with `--all-features` and
`--no-default-features`, `cargo test --doc --all-features`,
`cargo clippy --all-targets` with both `--all-features` and
`--no-default-features` and `-D warnings`, and `cargo doc --all-features
--document-private-items --no-deps` with `RUSTDOCFLAGS="-D warnings"`). Any
extra arguments (e.g. `--offline`) are forwarded to `test`, `clippy`, and `doc`.

CI (`.github/workflows/rust.yml`) runs those same checks with check-only
`cargo fmt --all -- --check`, plus building `example/iconc_example.json` and
checking shell syntax (`bash -n precommit.sh resources/scripts/*.sh`); `clippy`
runs on pinned toolchain `1.97.1`, while `fmt-and-doc` and `test` track
`stable`.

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
   from any directory; must be run on `main`, including `--dry-run`, which
   enforces `--allow-branch main` and includes it in the printed skipped
   `tag`/`push` commands; you will be prompted to confirm each live step). Like
   `bump-version.sh`, the crate name may be omitted (defaults to `--workspace`)
   and `-n` is a short alias for `--dry-run`:

   ```shell
   # Dry-run publish only on main (enforces --allow-branch main; skips and prints tag/push)
   ./resources/scripts/release.sh --dry-run iconc

   # Publish to crates.io, create the git tag, and push to the configured remote (main branch only)
   ./resources/scripts/release.sh
   # or explicitly:
   ./resources/scripts/release.sh iconc
   ```

6. Create a GitHub Release for the newly pushed tag.
