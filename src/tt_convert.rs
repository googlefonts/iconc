//! Built-in preflight + cubic-to-TrueType curve conversion, performed in memory.
//!
//! Reproduces the preflight that used to be applied destructively in the source editor before
//! exporting UFOs: Apply Rounding, Decompose, drop open contours, Convert to TT Curves, and the
//! UFO writer's 6-significant-digit coordinates.
//!
//! With `CurveMode::Fontc` only the preflight runs and the cubics are handed to fontc, which
//! converts them with cu2qu (tolerance UPEM/1000). Glyphs that are already TrueType (curve
//! conversion done before export) are detected and passed through.

mod curves;

use crate::error::{Error, Result};
use fontir::ir::{GlyphInstance, GlyphPathBuilder};
use glyphs_reader::{Font, Glyph, Layer, Node, NodeType, Shape};
use kurbo::{Affine, BezPath, PathEl, Point};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

const REF_UPEM: f64 = 960.0;
const MAX_COMPONENT_DEPTH: usize = 16;

/// Cubic-to-quadratic curve conversion strategy for all glyphs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CurveMode {
    /// Keep preflighted cubics and delegate conversion to `fontc` (`cu2qu`, tolerance UPEM/1000).
    #[default]
    Fontc,
    /// Built-in tangent-preserving cubic-to-quadratic conversion (legacy parity mode).
    Builtin,
}

impl fmt::Display for CurveMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fontc => f.write_str("fontc"),
            Self::Builtin => f.write_str("builtin"),
        }
    }
}

impl FromStr for CurveMode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "builtin" => Ok(Self::Builtin),
            "fontc" => Ok(Self::Fontc),
            other => Err(format!(
                "invalid curve mode '{other}' (expected 'builtin' or 'fontc')"
            )),
        }
    }
}

/// How a glyph's curves enter `fontc` after preflight.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum CurveHandling {
    /// Already TrueType / lines-only, or converted to quadratic splines by [`CurveMode::Builtin`].
    Quadratic,
    /// Cubic source handed to `fontc` (`cu2qu`) under [`CurveMode::Fontc`].
    Cubic,
}

/// Smooth-stripped node kind used throughout preflight and curve conversion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BaseNodeKind {
    Line,
    Curve,
    QCurve,
    OffCurve,
}

impl From<NodeType> for BaseNodeKind {
    fn from(t: NodeType) -> Self {
        match t {
            NodeType::Line | NodeType::LineSmooth => Self::Line,
            NodeType::Curve | NodeType::CurveSmooth => Self::Curve,
            NodeType::QCurve | NodeType::QCurveSmooth => Self::QCurve,
            NodeType::OffCurve => Self::OffCurve,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CurveKind {
    LinesOnly,
    Quadratic,
    Cubic,
}

struct FlattenedMaster<'a> {
    width: f64,
    height: Option<f64>,
    contours: Vec<Cow<'a, [Node]>>,
}

/// One contour slice paired with its output master slot and original `source.masters` index
/// (kept for deterministic reference-master tie-breaking).
#[derive(Clone, Copy)]
struct MasterContour<'a> {
    out_idx: usize,
    src_master: usize,
    nodes: &'a [Node],
}

/// Compact path-element discriminant packed 1 byte per element in [`CompactGlyph`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum PathTag {
    MoveTo,
    LineTo,
    QuadTo,
    CurveTo,
    ClosePath,
    EndContour,
}

/// Compact flat representation of a converted master glyph outline.
///
/// Packs all contours into a single 1-byte tag slice and a flat `f64` coordinate slice, avoiding
/// `kurbo::PathEl`'s 56-byte enum size and per-contour `Vec` allocations while preserving exact
/// `f64` coordinates for on-demand synthesis and `fontir` lowering.
#[derive(Clone, Debug, Default)]
pub(crate) struct CompactGlyph {
    pub width: f64,
    pub height: Option<f64>,
    pub vertical_origin: Option<f64>,
    pub tags: Box<[PathTag]>,
    pub coords: Box<[f64]>,
}

impl CompactGlyph {
    pub(crate) fn from_contours(
        width: f64,
        height: Option<f64>,
        vertical_origin: Option<f64>,
        contours: &[BezPath],
    ) -> Self {
        let (tag_count, coord_count) =
            contours.iter().fold((0usize, 0usize), |(t_acc, c_acc), c| {
                let els = c.elements();
                let coords: usize = els
                    .iter()
                    .map(|el| match el {
                        PathEl::MoveTo(_) | PathEl::LineTo(_) => 2,
                        PathEl::QuadTo(_, _) => 4,
                        PathEl::CurveTo(_, _, _) => 6,
                        PathEl::ClosePath => 0,
                    })
                    .sum();
                (t_acc + els.len() + 1, c_acc + coords)
            });

        let mut tags = Vec::with_capacity(tag_count);
        let mut coords = Vec::with_capacity(coord_count);
        for contour in contours {
            for &el in contour.elements() {
                match el {
                    PathEl::MoveTo(p0) => {
                        tags.push(PathTag::MoveTo);
                        coords.extend_from_slice(&[p0.x, p0.y]);
                    }
                    PathEl::LineTo(p0) => {
                        tags.push(PathTag::LineTo);
                        coords.extend_from_slice(&[p0.x, p0.y]);
                    }
                    PathEl::QuadTo(p0, p1) => {
                        tags.push(PathTag::QuadTo);
                        coords.extend_from_slice(&[p0.x, p0.y, p1.x, p1.y]);
                    }
                    PathEl::CurveTo(p0, p1, p2) => {
                        tags.push(PathTag::CurveTo);
                        coords.extend_from_slice(&[p0.x, p0.y, p1.x, p1.y, p2.x, p2.y]);
                    }
                    PathEl::ClosePath => tags.push(PathTag::ClosePath),
                }
            }
            tags.push(PathTag::EndContour);
        }
        Self {
            width,
            height,
            vertical_origin,
            tags: tags.into_boxed_slice(),
            coords: coords.into_boxed_slice(),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_instance(inst: &GlyphInstance) -> Self {
        Self::from_contours(
            inst.width,
            inst.height,
            inst.vertical_origin,
            &inst.contours,
        )
    }

    pub(crate) fn to_instance(&self) -> Result<GlyphInstance> {
        self.to_instance_with(self.width, self.height, self.vertical_origin, &self.coords)
    }

    pub(crate) fn to_instance_with(
        &self,
        width: f64,
        height: Option<f64>,
        vertical_origin: Option<f64>,
        coords: &[f64],
    ) -> Result<GlyphInstance> {
        let contours = rebuild_contours(&self.tags, coords)?;
        Ok(GlyphInstance {
            width,
            height,
            vertical_origin,
            contours,
            components: Vec::new(),
        })
    }
}

fn rebuild_contours(tags: &[PathTag], coords: &[f64]) -> Result<Vec<BezPath>> {
    let mut cursor = coords.iter().copied();
    let contour_count = tags.iter().filter(|&&t| t == PathTag::EndContour).count();
    let mut contours = Vec::with_capacity(contour_count);

    for contour_tags in tags.split_inclusive(|&t| t == PathTag::EndContour) {
        let Some((&PathTag::EndContour, body)) = contour_tags.split_last() else {
            return Err(Error::Synth("Unterminated contour in compact glyph".into()));
        };
        if let Some(&first) = body.first()
            && first != PathTag::MoveTo
        {
            return Err(Error::Synth(
                "Compact glyph contour must begin with MoveTo".into(),
            ));
        }
        let mut els = Vec::with_capacity(body.len());
        for &tag in body {
            els.push(match tag {
                PathTag::MoveTo => PathEl::MoveTo(next_point(&mut cursor)?),
                PathTag::LineTo => PathEl::LineTo(next_point(&mut cursor)?),
                PathTag::QuadTo => {
                    PathEl::QuadTo(next_point(&mut cursor)?, next_point(&mut cursor)?)
                }
                PathTag::CurveTo => PathEl::CurveTo(
                    next_point(&mut cursor)?,
                    next_point(&mut cursor)?,
                    next_point(&mut cursor)?,
                ),
                PathTag::ClosePath => PathEl::ClosePath,
                PathTag::EndContour => {
                    return Err(Error::Synth("Unexpected contour boundary".into()));
                }
            });
        }
        contours.push(BezPath::from_vec(els));
    }

    if cursor.next().is_some() {
        return Err(Error::Synth("Unconsumed compact glyph coordinates".into()));
    }
    Ok(contours)
}

fn next_point(cursor: &mut impl Iterator<Item = f64>) -> Result<Point> {
    let (Some(x), Some(y)) = (cursor.next(), cursor.next()) else {
        return Err(Error::Synth(
            "Insufficient compact glyph coordinates".into(),
        ));
    };
    Ok(Point::new(x, y))
}

/// Converts `glyph_name` directly into one `Option<CompactGlyph>` per entry in `master_indices`
/// (already ordered by `master_indices`), without intermediate glyph-object allocations.
pub(crate) fn convert_glyph_masters(
    source: &Font,
    glyph_name: &str,
    master_indices: &[usize],
    mode: CurveMode,
) -> Result<(Vec<Option<CompactGlyph>>, CurveHandling)> {
    let glyph = source.glyphs.get(glyph_name).ok_or_else(|| {
        Error::InvalidConfig(format!(
            "Glyph '{glyph_name}' listed in glyph order not found in glyphs"
        ))
    })?;
    let (curve_kind, _) = glyph_curve_kind(source, glyph, 0, &mut None)?;
    let handling = match (curve_kind, mode) {
        (CurveKind::Cubic, CurveMode::Fontc) => CurveHandling::Cubic,
        _ => CurveHandling::Quadratic,
    };
    // Already TrueType: quadratic curves and no cubics. Its already-converted points must not be
    // re-rounded; everything else (cubic or lines only) gets Apply Rounding.
    let round = curve_kind != CurveKind::Quadratic;
    let upem_scale = (f64::from(source.units_per_em) / REF_UPEM).max(f64::EPSILON);

    let flat: Vec<Option<FlattenedMaster<'_>>> = master_indices
        .iter()
        .map(|&src_m| flatten_master(source, glyph, src_m, round))
        .collect::<Result<_>>()?;
    let conv_mode = (curve_kind == CurveKind::Cubic).then_some(mode);
    let contours_out = convert_contours(&glyph.name, &flat, master_indices, conv_mode, upem_scale)?;

    let instances = flat
        .into_iter()
        .zip(contours_out)
        .map(|(slot, contours)| {
            slot.map(|m| CompactGlyph::from_contours(m.width, m.height, None, &contours))
        })
        .collect();
    Ok((instances, handling))
}

fn convert_contours(
    glyph_name: &str,
    flat: &[Option<FlattenedMaster<'_>>],
    master_indices: &[usize],
    conv_mode: Option<CurveMode>,
    upem_scale: f64,
) -> Result<Vec<Vec<BezPath>>> {
    let mut contours_out: Vec<Vec<BezPath>> = flat
        .iter()
        .map(|slot| Vec::with_capacity(slot.as_ref().map_or(0, |m| m.contours.len())))
        .collect();
    let present: Vec<_> = flat
        .iter()
        .enumerate()
        .filter_map(|(out_idx, slot)| {
            slot.as_ref()
                .map(|m| (out_idx, master_indices[out_idx], m.contours.as_slice()))
        })
        .collect();
    let num_contours = present.first().map_or(0, |&(_, _, c)| c.len());
    let compatible = present.iter().all(|&(_, _, c)| c.len() == num_contours);

    if !compatible {
        for &(out_idx, src_master, contours) in &present {
            for nodes in contours {
                let single = [MasterContour {
                    out_idx,
                    src_master,
                    nodes,
                }];
                convert_contour_group(
                    glyph_name,
                    &single,
                    conv_mode,
                    upem_scale,
                    &mut contours_out,
                )?;
            }
        }
        return Ok(contours_out);
    }

    let mut group = Vec::with_capacity(present.len());
    for ci in 0..num_contours {
        group.clear();
        group.extend(
            present
                .iter()
                .map(|&(out_idx, src_master, contours)| MasterContour {
                    out_idx,
                    src_master,
                    nodes: &contours[ci],
                }),
        );
        convert_contour_group(glyph_name, &group, conv_mode, upem_scale, &mut contours_out)?;
    }
    Ok(contours_out)
}

/// `mode == None`: the glyph has no cubic curves (already TrueType or lines only), so only the
/// structural preflight applies.
fn convert_contour_group(
    glyph_name: &str,
    group: &[MasterContour<'_>],
    mode: Option<CurveMode>,
    upem_scale: f64,
    contours_out: &mut [Vec<BezPath>],
) -> Result<()> {
    match mode {
        Some(CurveMode::Builtin) => {
            curves::convert_contour_group(glyph_name, group, upem_scale, contours_out)
        }
        Some(CurveMode::Fontc) | None => preflight_contour_group(glyph_name, group, contours_out),
    }
}

/// Returns `(curve_kind, max_component_height)` for `glyph`, memoizing resolved component DAG
/// nodes. Returns `(CurveKind::Cubic, 0)` early once a cubic path is seen before any component
/// (exact [`MAX_COMPONENT_DEPTH`] enforcement on active masters is also performed in
/// `flatten_component`).
fn glyph_curve_kind<'a>(
    font: &'a Font,
    glyph: &'a Glyph,
    depth: usize,
    memo: &mut Option<HashMap<&'a str, (CurveKind, usize)>>,
) -> Result<(CurveKind, usize)> {
    if depth > MAX_COMPONENT_DEPTH {
        return Err(Error::Parse(format!(
            "component nesting too deep in '{}'",
            glyph.name
        )));
    }
    if let Some(&(cached_kind, cached_height)) =
        memo.as_ref().and_then(|m| m.get(glyph.name.as_str()))
    {
        if depth + cached_height > MAX_COMPONENT_DEPTH {
            return Err(Error::Parse(format!(
                "component nesting too deep in '{}'",
                glyph.name
            )));
        }
        return Ok((cached_kind, cached_height));
    }
    let mut kind = CurveKind::LinesOnly;
    let mut max_height = 0usize;
    let mut saw_component = false;
    for shape in glyph
        .layers
        .iter()
        .filter(|l| l.is_master())
        .flat_map(|l| &l.shapes)
    {
        let shape_kind = match shape {
            Shape::Path(p) if p.closed => classify_nodes(&p.nodes),
            Shape::Path(_) => CurveKind::LinesOnly,
            Shape::Component(c) => {
                saw_component = true;
                match font.glyphs.get(c.name.as_str()) {
                    Some(base) => {
                        let (ck, ch) = glyph_curve_kind(font, base, depth + 1, memo)?;
                        max_height = max_height.max(ch + 1);
                        ck
                    }
                    None => CurveKind::LinesOnly,
                }
            }
        };
        if shape_kind == CurveKind::Cubic {
            kind = CurveKind::Cubic;
            if !saw_component {
                return Ok((CurveKind::Cubic, 0));
            }
        } else if shape_kind == CurveKind::Quadratic && kind != CurveKind::Cubic {
            kind = CurveKind::Quadratic;
        }
    }
    if saw_component {
        memo.get_or_insert_with(HashMap::new)
            .insert(glyph.name.as_str(), (kind, max_height));
    }
    Ok((kind, max_height))
}

fn classify_nodes(nodes: &[Node]) -> CurveKind {
    let mut kind = CurveKind::LinesOnly;
    let mut has_on_curve = false;
    let mut has_off_curve = false;
    for node in nodes {
        match BaseNodeKind::from(node.node_type) {
            BaseNodeKind::Curve => return CurveKind::Cubic,
            BaseNodeKind::QCurve => {
                has_on_curve = true;
                kind = CurveKind::Quadratic;
            }
            BaseNodeKind::Line => has_on_curve = true,
            BaseNodeKind::OffCurve => has_off_curve = true,
        }
    }
    if has_off_curve && !has_on_curve {
        CurveKind::Quadratic
    } else {
        kind
    }
}

fn flatten_master<'a>(
    font: &'a Font,
    glyph: &'a Glyph,
    master_idx: usize,
    round: bool,
) -> Result<Option<FlattenedMaster<'a>>> {
    let Some(layer) = master_layer(glyph, &font.masters[master_idx].id) else {
        return Ok(None);
    };
    let mut contours = Vec::with_capacity(layer.shapes.len());
    flatten_layer_into(font, glyph, layer, master_idx, 0, round, &mut contours)?;
    Ok(Some(FlattenedMaster {
        width: layer.width.into_inner(),
        height: layer.vert_width.map(Into::into),
        contours,
    }))
}

fn master_layer<'a>(glyph: &'a Glyph, master_id: &str) -> Option<&'a Layer> {
    glyph
        .layers
        .iter()
        .find(|l| l.is_master() && l.layer_id == master_id)
}

fn flatten_layer_into<'a>(
    font: &'a Font,
    glyph: &'a Glyph,
    layer: &'a Layer,
    master_idx: usize,
    depth: usize,
    round: bool,
    out: &mut Vec<Cow<'a, [Node]>>,
) -> Result<()> {
    for shape in &layer.shapes {
        match shape {
            Shape::Path(path) if path.closed && !path.nodes.is_empty() => {
                out.push(if round {
                    round_nodes(&path.nodes)
                } else {
                    Cow::Borrowed(&path.nodes)
                });
            }
            Shape::Path(_) => {}
            Shape::Component(comp) => flatten_component(
                font,
                &glyph.name,
                comp.name.as_str(),
                comp.transform,
                master_idx,
                depth + 1,
                round,
                out,
            )?,
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn flatten_component<'a>(
    font: &'a Font,
    parent_name: &str,
    comp_name: &str,
    transform: Affine,
    master_idx: usize,
    depth: usize,
    round: bool,
    out: &mut Vec<Cow<'a, [Node]>>,
) -> Result<()> {
    let base_glyph = font.glyphs.get(comp_name).ok_or_else(|| {
        Error::Parse(format!(
            "'{parent_name}' references missing component '{comp_name}'"
        ))
    })?;
    if depth > MAX_COMPONENT_DEPTH {
        return Err(Error::Parse(format!(
            "component nesting too deep in '{}'",
            base_glyph.name
        )));
    }
    let base_layer = master_layer(base_glyph, &font.masters[master_idx].id).ok_or_else(|| {
        Error::Parse(format!(
            "glyph '{}' has no layer for master {}",
            base_glyph.name, font.masters[master_idx].name
        ))
    })?;
    let start = out.len();
    flatten_layer_into(font, base_glyph, base_layer, master_idx, depth, round, out)?;
    // Apply each component's affine in-place from innermost to outermost so nested transforms
    // preserve exact `t_outer * (t_inner * pt)` rounding.
    for contour in &mut out[start..] {
        for node in contour.to_mut() {
            node.pt = transform * node.pt;
        }
    }
    Ok(())
}

/// "Apply Rounding": rounds every node except pre-converted TrueType off-curves.
/// Returns a borrowed slice when every coordinate is already integral.
fn round_nodes(nodes: &[Node]) -> Cow<'_, [Node]> {
    if nodes.iter().all(|n| !n.is_on_curve())
        || nodes
            .iter()
            .all(|n| n.pt.x.fract() == 0.0 && n.pt.y.fract() == 0.0)
    {
        return Cow::Borrowed(nodes);
    }
    if !nodes
        .iter()
        .any(|n| BaseNodeKind::from(n.node_type) == BaseNodeKind::QCurve)
    {
        return Cow::Owned(
            nodes
                .iter()
                .map(|&n| Node {
                    pt: n.pt.round(),
                    ..n
                })
                .collect(),
        );
    }
    // Walk backwards so each off-curve knows in O(1) whether the next cyclic on-curve is a QCurve.
    let mut next_is_qcurve = nodes
        .iter()
        .find(|n| n.is_on_curve())
        .is_some_and(|on| BaseNodeKind::from(on.node_type) == BaseNodeKind::QCurve);
    let mut out = nodes.to_vec();
    for node in out.iter_mut().rev() {
        if node.is_on_curve() {
            next_is_qcurve = BaseNodeKind::from(node.node_type) == BaseNodeKind::QCurve;
            node.pt = node.pt.round();
        } else if !next_is_qcurve {
            node.pt = node.pt.round();
        }
    }
    Cow::Owned(out)
}

fn select_ref_nodes<'a>(group: &[MasterContour<'a>]) -> Option<&'a [Node]> {
    group
        .iter()
        .max_by_key(|mc| (mc.nodes.len(), mc.src_master))
        .map(|mc| mc.nodes)
}

fn same_structure(a: &[Node], b: &[Node]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.is_on_curve() == y.is_on_curve())
}

/// Index of the node the source used as the contour start (the first UFO point).
fn start_index(nodes: &[Node]) -> usize {
    if nodes.is_empty() {
        return 0;
    }
    if !nodes[0].is_on_curve() {
        return nodes.iter().rposition(Node::is_on_curve).unwrap_or(0);
    }
    let last = nodes.len() - 1;
    let first_kind = BaseNodeKind::from(nodes[0].node_type);
    let last_kind = BaseNodeKind::from(nodes[last].node_type);
    if first_kind != BaseNodeKind::Line
        || matches!(last_kind, BaseNodeKind::OffCurve | BaseNodeKind::Line)
    {
        return 0;
    }
    // The exporter writes "line-closed" and "curve-closed" contours identically here; the source
    // overwhelmingly starts at the lowest (then leftmost) point.
    let min_on = nodes
        .iter()
        .filter(|n| n.is_on_curve())
        .min_by(|a, b| a.pt.y.total_cmp(&b.pt.y).then(a.pt.x.total_cmp(&b.pt.x)));
    if min_on.is_some_and(|n| n.pt == nodes[last].pt) {
        last
    } else {
        0
    }
}

fn preflight_contour_group(
    glyph_name: &str,
    group: &[MasterContour<'_>],
    contours_out: &mut [Vec<BezPath>],
) -> Result<()> {
    let Some(ref_nodes) = select_ref_nodes(group) else {
        return Ok(());
    };
    let ref_start = start_index(ref_nodes);
    for mc in group {
        let start = if group.len() == 1 || same_structure(mc.nodes, ref_nodes) {
            ref_start
        } else {
            start_index(mc.nodes)
        };
        let path = build_preflight_path(glyph_name, mc.nodes, start)?;
        contours_out[mc.out_idx].push(path);
    }
    Ok(())
}

fn build_preflight_path(glyph_name: &str, nodes: &[Node], start: usize) -> Result<BezPath> {
    let mut builder = GlyphPathBuilder::new(nodes.len());
    for n in nodes[start..].iter().chain(&nodes[..start]) {
        push_node(
            &mut builder,
            n.pt,
            BaseNodeKind::from(n.node_type),
            glyph_name,
        )?;
    }
    builder
        .build()
        .map_err(|e| Error::Parse(format!("invalid path in '{glyph_name}': {e}")))
}

fn push_node(
    builder: &mut GlyphPathBuilder,
    pt: Point,
    kind: BaseNodeKind,
    glyph_name: &str,
) -> Result<()> {
    let res = match kind {
        BaseNodeKind::Line => builder.line_to(pt),
        BaseNodeKind::Curve => builder.curve_to(pt),
        BaseNodeKind::QCurve => builder.qcurve_to(pt),
        BaseNodeKind::OffCurve => builder.offcurve(pt),
    };
    res.map_err(|e| Error::Parse(format!("invalid point in '{glyph_name}': {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_inst(slot: &Option<CompactGlyph>) -> GlyphInstance {
        slot.as_ref().unwrap().to_instance().unwrap()
    }

    fn test_font(glyphs_plist: &str) -> Font {
        let plist = format!(
            r#"{{
.formatVersion = 3;
axes = ({{ name = Weight; tag = wght; }});
familyName = "Test";
fontMaster = (
  {{ axesValues = (80); id = "M0"; name = Regular; }},
  {{ axesValues = (126); id = "M1"; name = Bold; }}
);
glyphs = (
{glyphs_plist}
);
unitsPerEm = 960;
versionMajor = 1;
versionMinor = 0;
}}"#
        );
        Font::load_from_string(&plist).expect("parse test font")
    }

    #[test]
    fn test_curve_mode_from_str() {
        assert_eq!(CurveMode::from_str("builtin").unwrap(), CurveMode::Builtin);
        assert_eq!(CurveMode::from_str("Fontc").unwrap(), CurveMode::Fontc);
        assert!(CurveMode::from_str("unknown").is_err());
    }

    #[test]
    fn test_builtin_vs_fontc_cubic_open_contour_and_component() {
        let glyphs = r#"
{
  glyphname = base;
  layers = (
    {
      layerId = "M0";
      shapes = (
        { closed = 1; nodes = ((100.4,100.6,l),(480,100,o),(860,480,o),(860,860,cs),(100,860,l)); },
        { closed = 0; nodes = ((0,0,l),(960,960,l)); }
      );
      width = 960;
    },
    {
      layerId = "M1";
      shapes = (
        { closed = 1; nodes = ((80,80,l),(480,80,o),(880,480,o),(880,880,cs),(80,880,l)); }
      );
      width = 960;
    }
  );
},
{
  glyphname = comp_alias;
  layers = (
    { layerId = "M0"; shapes = ({ ref = base; }); width = 960; },
    { layerId = "M1"; shapes = ({ ref = base; }); width = 960; }
  );
}"#;
        let font = test_font(glyphs);

        let (insts_b, handling_b) =
            convert_glyph_masters(&font, "comp_alias", &[1, 0], CurveMode::Builtin).unwrap();
        assert_eq!(handling_b, CurveHandling::Quadratic);
        assert_eq!(insts_b.len(), 2);
        let m0 = to_inst(&insts_b[1]);
        assert_eq!(m0.contours.len(), 1, "open contour must be dropped");
        assert!(m0.components.is_empty(), "components must be flattened");
        assert!(
            m0.contours[0]
                .elements()
                .iter()
                .any(|e| matches!(e, PathEl::QuadTo(..)))
        );
        assert!(
            !m0.contours[0]
                .elements()
                .iter()
                .any(|e| matches!(e, PathEl::CurveTo(..)))
        );
        assert_eq!(
            m0.contours[0].elements()[0],
            PathEl::MoveTo(Point::new(100.0, 101.0))
        );

        let (insts_f, handling_f) =
            convert_glyph_masters(&font, "base", &[0, 1], CurveMode::Fontc).unwrap();
        assert_eq!(handling_f, CurveHandling::Cubic);
        let m0_f = to_inst(&insts_f[0]);
        assert!(
            m0_f.contours[0]
                .elements()
                .iter()
                .any(|e| matches!(e, PathEl::CurveTo(..)))
        );
    }

    #[test]
    fn test_mixed_qcurve_and_cubic_preserves_qcurve_offcurves() {
        let glyphs = r#"
{
  glyphname = mixed;
  layers = (
    {
      layerId = "M0";
      shapes = (
        { closed = 1; nodes = ((100.25,200.75,o),(200,300,q),(300,200,l),(100,100,l)); },
        { closed = 1; nodes = ((400,400,l),(500,400,o),(600,500,o),(600,600,cs),(400,600,l)); }
      );
      width = 960;
    },
    {
      layerId = "M1";
      shapes = (
        { closed = 1; nodes = ((100.25,200.75,o),(200,300,q),(300,200,l),(100,100,l)); },
        { closed = 1; nodes = ((380,380,l),(500,380,o),(620,500,o),(620,620,cs),(380,620,l)); }
      );
      width = 960;
    }
  );
}"#;
        let font = test_font(glyphs);
        let (insts, handling) =
            convert_glyph_masters(&font, "mixed", &[0, 1], CurveMode::Builtin).unwrap();
        assert_eq!(handling, CurveHandling::Quadratic);
        let m0 = to_inst(&insts[0]);
        assert_eq!(m0.contours.len(), 2);
        assert!(
            m0.contours[0]
                .elements()
                .iter()
                .any(|e| *e == PathEl::QuadTo(Point::new(100.25, 200.75), Point::new(200.0, 300.0)))
        );
    }

    #[test]
    fn test_already_tt_skips_rounding_and_reports_quadratic() {
        let glyphs = r#"
{
  glyphname = tt_only;
  layers = (
    {
      layerId = "M0";
      shapes = ({ closed = 1; nodes = ((100.25,100.75,l),(200.5,300.5,o),(300.25,200.75,q)); });
      width = 960;
    },
    {
      layerId = "M1";
      shapes = ({ closed = 1; nodes = ((100.25,100.75,l),(200.5,300.5,o),(300.25,200.75,q)); });
      width = 960;
    }
  );
}"#;
        let font = test_font(glyphs);
        let (insts, handling) =
            convert_glyph_masters(&font, "tt_only", &[0, 1], CurveMode::Fontc).unwrap();
        assert_eq!(handling, CurveHandling::Quadratic);
        let m0 = to_inst(&insts[0]);
        assert_eq!(
            m0.contours[0].elements()[0],
            PathEl::MoveTo(Point::new(100.25, 100.75))
        );
    }

    #[test]
    fn test_round_nodes_borrows_integral_and_preserves_cyclic_qcurve_offcurves() {
        let integral = [
            Node {
                pt: Point::new(10.0, 20.0),
                node_type: NodeType::Line,
            },
            Node {
                pt: Point::new(30.0, 40.0),
                node_type: NodeType::Line,
            },
        ];
        assert!(matches!(round_nodes(&integral), Cow::Borrowed(_)));

        let mixed = [
            Node {
                pt: Point::new(10.4, 20.6),
                node_type: NodeType::QCurve,
            },
            Node {
                pt: Point::new(30.4, 40.6),
                node_type: NodeType::OffCurve,
            },
            Node {
                pt: Point::new(50.4, 60.6),
                node_type: NodeType::Curve,
            },
            Node {
                pt: Point::new(70.25, 80.75),
                node_type: NodeType::OffCurve,
            },
        ];
        let rounded = round_nodes(&mixed);
        assert_eq!(rounded[0].pt, Point::new(10.0, 21.0));
        assert_eq!(rounded[1].pt, Point::new(30.0, 41.0));
        assert_eq!(rounded[2].pt, Point::new(50.0, 61.0));
        assert_eq!(rounded[3].pt, Point::new(70.25, 80.75));
    }

    #[test]
    fn test_retracted_handle_split_and_collinear_cubic() {
        let glyphs = r#"
{
  glyphname = split_and_line;
  layers = (
    {
      layerId = "M0";
      shapes = ({
        closed = 1;
        nodes = (
          (0,0,l),
          (0,0,o),(600,100,o),(900,800,c),
          (600,800,o),(300,800,o),(0,800,c)
        );
      });
      width = 960;
    },
    {
      layerId = "M1";
      shapes = ({
        closed = 1;
        nodes = (
          (0,0,l),
          (0,0,o),(620,120,o),(900,800,c),
          (600,800,o),(300,800,o),(0,800,c)
        );
      });
      width = 960;
    }
  );
}"#;
        let font = test_font(glyphs);
        let (insts, handling) =
            convert_glyph_masters(&font, "split_and_line", &[0, 1], CurveMode::Builtin).unwrap();
        assert_eq!(handling, CurveHandling::Quadratic);
        let inst = to_inst(&insts[0]);
        let elems = inst.contours[0].elements();
        assert!(
            elems
                .iter()
                .any(|e| *e == PathEl::LineTo(Point::new(0.0, 800.0)))
        );
        assert!(elems.iter().any(|e| matches!(e, PathEl::QuadTo(..))));
        assert!(!elems.iter().any(|e| matches!(e, PathEl::CurveTo(..))));
    }

    #[test]
    fn test_nested_component_transforms_and_missing_master() {
        let glyphs = r#"
{
  glyphname = leaf;
  layers = ({
    layerId = "M0";
    shapes = ({ closed = 1; nodes = ((100,100,l),(200,100,l),(200,200,l)); });
    width = 960;
  });
},
{
  glyphname = mid;
  layers = ({ layerId = "M0"; shapes = ({ pos = (10,20); ref = leaf; }); width = 960; });
},
{
  glyphname = top;
  layers = ({ layerId = "M0"; shapes = ({ ref = mid; scale = (2,2); }); width = 960; });
}"#;
        let font = test_font(glyphs);
        let (insts, handling) =
            convert_glyph_masters(&font, "top", &[0, 1], CurveMode::Builtin).unwrap();
        assert_eq!(handling, CurveHandling::Quadratic);
        assert!(insts[1].is_none(), "missing master layer must produce None");
        let m0 = to_inst(&insts[0]);
        assert_eq!(
            m0.contours[0].elements()[0],
            PathEl::MoveTo(Point::new(220.0, 240.0))
        );
    }

    #[test]
    fn test_all_offcurve_contours_classified_quadratic_and_preserved_in_builtin() {
        let off2 = "((100.25,200.75,o),(300.75,400.25,o))";
        let off3 = "((100.25,100.75,o),(200.75,300.25,o),(300.25,100.75,o))";
        let off4 = "((100.25,100.25,o),(300.75,100.25,o),(300.75,300.75,o),(100.25,300.75,o))";
        let cubic = "((400,400,l),(500,400,o),(600,500,o),(600,600,cs),(400,600,l))";
        let glyphs = format!(
            r#"
{{
  glyphname = pure_off3;
  layers = (
    {{ layerId = "M0"; shapes = ({{ closed = 1; nodes = {off3}; }}); width = 960; }},
    {{ layerId = "M1"; shapes = ({{ closed = 1; nodes = {off3}; }}); width = 960; }}
  );
}},
{{
  glyphname = mixed_off;
  layers = (
    {{
      layerId = "M0";
      shapes = (
        {{ closed = 1; nodes = {off2}; }},
        {{ closed = 1; nodes = {off3}; }},
        {{ closed = 1; nodes = {off4}; }},
        {{ closed = 1; nodes = {cubic}; }}
      );
      width = 960;
    }},
    {{
      layerId = "M1";
      shapes = (
        {{ closed = 1; nodes = {off2}; }},
        {{ closed = 1; nodes = {off3}; }},
        {{ closed = 1; nodes = {off4}; }},
        {{ closed = 1; nodes = {cubic}; }}
      );
      width = 960;
    }}
  );
}},
{{
  glyphname = mismatched_off;
  layers = (
    {{
      layerId = "M0";
      shapes = ({{ closed = 1; nodes = {off3}; }}, {{ closed = 1; nodes = {cubic}; }});
      width = 960;
    }},
    {{
      layerId = "M1";
      shapes = ({{ closed = 1; nodes = {off4}; }}, {{ closed = 1; nodes = {cubic}; }});
      width = 960;
    }}
  );
}}"#
        );
        let font = test_font(&glyphs);

        let (pure, handling) =
            convert_glyph_masters(&font, "pure_off3", &[0, 1], CurveMode::Fontc).unwrap();
        assert_eq!(handling, CurveHandling::Quadratic);
        let expected_off3 = [
            PathEl::MoveTo(Point::new(200.25, 100.75)),
            PathEl::QuadTo(Point::new(100.25, 100.75), Point::new(150.5, 200.5)),
            PathEl::QuadTo(Point::new(200.75, 300.25), Point::new(250.5, 200.5)),
            PathEl::QuadTo(Point::new(300.25, 100.75), Point::new(200.25, 100.75)),
            PathEl::ClosePath,
        ];
        assert_eq!(
            to_inst(&pure[0]).contours[0].elements(),
            expected_off3.as_slice()
        );

        let (mixed_b, _) =
            convert_glyph_masters(&font, "mixed_off", &[0, 1], CurveMode::Builtin).unwrap();
        let (mixed_f, _) =
            convert_glyph_masters(&font, "mixed_off", &[0, 1], CurveMode::Fontc).unwrap();
        let mb = to_inst(&mixed_b[0]);
        let mf = to_inst(&mixed_f[0]);
        assert_eq!(mb.contours[0].elements(), mf.contours[0].elements());
        assert_eq!(mb.contours[1].elements(), expected_off3.as_slice());
        assert_eq!(mb.contours[2].elements(), mf.contours[2].elements());
        assert_eq!(mb.contours[0].elements().len(), 4);
        assert_eq!(mb.contours[2].elements().len(), 6);

        let (mismatched_b, _) =
            convert_glyph_masters(&font, "mismatched_off", &[0, 1], CurveMode::Builtin).unwrap();
        assert_eq!(
            to_inst(&mismatched_b[0]).contours[0].elements(),
            expected_off3.as_slice()
        );
        assert_eq!(
            to_inst(&mismatched_b[1]).contours[0].elements(),
            mf.contours[2].elements()
        );
    }

    #[test]
    fn test_builtin_non_two_offcurve_curve_and_line_segments() {
        let glyphs = r#"
{
  glyphname = one_off_curve;
  layers = (
    { layerId = "M0"; shapes = ({ closed = 1; nodes = ((0,0,l),(200,400,o),(400,0,c)); }); width = 960; }
  );
},
{
  glyphname = three_off_curve;
  layers = (
    { layerId = "M0"; shapes = ({ closed = 1; nodes = ((0,0,l),(100,200,o),(200,300,o),(300,200,o),(400,0,c)); }); width = 960; }
  );
},
{
  glyphname = line_with_off;
  layers = (
    {
      layerId = "M0";
      shapes = (
        { closed = 1; nodes = ((0,0,l),(100,200,o),(200,0,l)); },
        { closed = 1; nodes = ((400,400,l),(500,400,o),(600,500,o),(600,600,c)); }
      );
      width = 960;
    }
  );
}"#;
        let font = test_font(glyphs);

        let (one_off, _) =
            convert_glyph_masters(&font, "one_off_curve", &[0], CurveMode::Builtin).unwrap();
        assert_eq!(
            to_inst(&one_off[0]).contours[0].elements(),
            &[
                PathEl::MoveTo(Point::new(0.0, 0.0)),
                PathEl::QuadTo(Point::new(200.0, 400.0), Point::new(400.0, 0.0)),
                PathEl::LineTo(Point::new(0.0, 0.0)),
                PathEl::ClosePath,
            ]
        );

        assert!(matches!(
            convert_glyph_masters(&font, "three_off_curve", &[0], CurveMode::Builtin),
            Err(Error::Parse(_))
        ));
        assert!(matches!(
            convert_glyph_masters(&font, "line_with_off", &[0], CurveMode::Builtin),
            Err(Error::Parse(_))
        ));
    }

    #[test]
    fn test_compact_glyph_roundtrip_and_malformed_guards() {
        let mut c1 = BezPath::new();
        c1.move_to((10.0, 20.0));
        c1.line_to((30.0, 40.0));
        c1.quad_to((50.0, 60.0), (70.0, 80.0));
        c1.curve_to((90.0, 100.0), (110.0, 120.0), (130.0, 140.0));
        c1.close_path();
        let c2 = BezPath::new();
        let mut c3 = BezPath::new();
        c3.move_to((1.5, 2.5));
        c3.line_to((3.5, 4.5));
        let orig = GlyphInstance {
            width: 960.0,
            height: Some(800.0),
            vertical_origin: Some(720.0),
            contours: vec![c1, c2, c3],
            components: Vec::new(),
        };
        let compact = CompactGlyph::from_instance(&orig);
        let roundtrip = compact.to_instance().unwrap();
        assert_eq!(roundtrip.width, orig.width);
        assert_eq!(roundtrip.height, orig.height);
        assert_eq!(roundtrip.vertical_origin, orig.vertical_origin);
        assert_eq!(roundtrip.contours.len(), 3);
        for (a, b) in roundtrip.contours.iter().zip(&orig.contours) {
            assert_eq!(a.elements(), b.elements());
        }

        // Empty glyph round-trips cleanly with zero tags/coords.
        let empty = CompactGlyph::default();
        assert!(empty.to_instance().unwrap().contours.is_empty());

        // Malformed compact buffers return Err instead of panicking.
        let unterminated = CompactGlyph {
            tags: Box::from([PathTag::MoveTo]),
            coords: Box::from([1.0, 2.0]),
            ..CompactGlyph::default()
        };
        assert!(unterminated.to_instance().is_err());

        let short_coords = CompactGlyph {
            tags: Box::from([PathTag::MoveTo, PathTag::EndContour]),
            coords: Box::from([1.0]),
            ..CompactGlyph::default()
        };
        assert!(short_coords.to_instance().is_err());

        let missing_move_to = CompactGlyph {
            tags: Box::from([PathTag::ClosePath, PathTag::EndContour]),
            coords: Box::default(),
            ..CompactGlyph::default()
        };
        assert!(missing_move_to.to_instance().is_err());

        let extra_coords = CompactGlyph {
            tags: Box::from([PathTag::MoveTo, PathTag::EndContour]),
            coords: Box::from([1.0, 2.0, 3.0]),
            ..CompactGlyph::default()
        };
        assert!(extra_coords.to_instance().is_err());
    }
}
