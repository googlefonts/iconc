//! Built-in cubic-to-TrueType curve solver and approximation math (`--tt-curves builtin`).
//!
//! Per cubic segment across a compatible contour group, picks one of:
//! * `Line`: control points collinear in every master.
//! * `Q1`: one off-curve at `2·P2 − E`, where `E` intersects the end tangents.
//! * `K2`: two off-curves at `0.7546` along the end tangents.
//! * `Split`: split at `t = 0.5` when a handle is retracted; the retracted half gets one off-curve
//!   at `0.88` along its live tangent.
//! * `C2` / `C4`: cu2qu-style 2 or 4 off-curves (tangent ratio `0.75`).

use super::{
    BaseNodeKind, MasterContour, preflight_contour_group, push_node, same_structure,
    select_ref_nodes, start_index,
};
use crate::error::{Error, Result};
use fontir::ir::GlyphPathBuilder;
use glyphs_reader::Node;
use kurbo::{BezPath, CubicBez, Line, ParamCurve, Point, Vec2};
use std::fmt::Write as _;

const K_TANGENT: f64 = 0.7546;
const K_CU2QU: f64 = 0.75;
const K_RETRACTED: f64 = 0.88;
const TOL_Q1: f64 = 5.0408;
const TOL_K2: f64 = 3.235;
const TOL_C2: f64 = 3.2982;

struct Segment {
    start: Point,
    offs: Vec<Point>,
    end: Point,
    kind: BaseNodeKind,
}

impl Segment {
    fn is_quadratic(&self) -> bool {
        self.kind == BaseNodeKind::QCurve
            || (self.kind == BaseNodeKind::Curve && self.offs.len() == 1)
    }

    fn as_cubic(&self) -> CubicBez {
        match self.offs.as_slice() {
            [p1, p2] => CubicBez::new(self.start, *p1, *p2, self.end),
            _ => CubicBez::new(self.start, self.start, self.end, self.end),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FittedBranch {
    Line,
    Q1,
    K2,
    C2,
    C4,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SegmentDecision {
    Line,
    PassthroughQCurve,
    Cubic(FittedBranch),
    Split {
        dead_is_second: bool,
        live_branch: FittedBranch,
        dead_collinear: bool,
    },
}

impl SegmentDecision {
    fn end_kind(self) -> BaseNodeKind {
        match self {
            Self::Line | Self::Cubic(FittedBranch::Line) => BaseNodeKind::Line,
            Self::PassthroughQCurve | Self::Cubic(_) | Self::Split { .. } => BaseNodeKind::QCurve,
        }
    }
}

pub(super) fn convert_contour_group(
    glyph_name: &str,
    group: &[MasterContour<'_>],
    upem_scale: f64,
    contours_out: &mut [Vec<BezPath>],
) -> Result<()> {
    let Some(ref_nodes) = select_ref_nodes(group) else {
        return Ok(());
    };
    // Masters can only share the start point and per-segment decisions when their on/off-curve
    // structure matches; otherwise convert each master independently.
    if group.len() > 1 && group.iter().any(|mc| !same_structure(mc.nodes, ref_nodes)) {
        for mc in group {
            convert_contour_group(
                glyph_name,
                std::slice::from_ref(mc),
                upem_scale,
                contours_out,
            )?;
        }
        return Ok(());
    }
    if ref_nodes.iter().all(|n| !n.is_on_curve()) {
        return preflight_contour_group(glyph_name, group, contours_out);
    }
    let start = start_index(ref_nodes);

    let segs: Vec<Vec<Segment>> = group
        .iter()
        .map(|mc| segments_from(mc.nodes, start))
        .collect();
    validate_segments(glyph_name, &segs)?;
    let num_segs = segs[0].len();
    if group.len() > 1 && has_mixed_quadratic(&segs) {
        for mc in group {
            convert_contour_group(
                glyph_name,
                std::slice::from_ref(mc),
                upem_scale,
                contours_out,
            )?;
        }
        return Ok(());
    }

    let decisions: Vec<SegmentDecision> = (0..num_segs)
        .map(|si| decide_segment_column(&segs, si, upem_scale))
        .collect();
    for (mc, master_segs) in group.iter().zip(&segs) {
        let path = build_converted_contour(master_segs, &decisions, glyph_name)?;
        contours_out[mc.out_idx].push(path);
    }
    Ok(())
}

fn validate_segments(glyph_name: &str, segs: &[Vec<Segment>]) -> Result<()> {
    for seg in segs.iter().flatten() {
        let reason = match (seg.kind, seg.offs.len()) {
            (BaseNodeKind::Line, n @ 1..) => format!("line segment has {n} off-curve point(s)"),
            (BaseNodeKind::Curve, n @ 3..) => {
                format!("curve segment has {n} off-curve points (expected at most 2)")
            }
            (BaseNodeKind::OffCurve, _) => "unexpected off-curve segment endpoint".into(),
            _ => continue,
        };
        return Err(Error::Parse(format!(
            "invalid path in '{glyph_name}': {reason}"
        )));
    }
    Ok(())
}

fn has_mixed_quadratic(segs: &[Vec<Segment>]) -> bool {
    let (first, rest) = (&segs[0], &segs[1..]);
    (0..first.len()).any(|si| {
        let is_qcurve = first[si].is_quadratic();
        rest.iter().any(|s| s[si].is_quadratic() != is_qcurve)
    })
}

fn segments_from(nodes: &[Node], start_idx: usize) -> Vec<Segment> {
    let first = nodes[start_idx];
    let capacity = nodes.iter().filter(|n| n.is_on_curve()).count().max(1);
    let mut segs = Vec::with_capacity(capacity);
    let mut prev = first.pt;
    let mut offs = Vec::new();
    for n in nodes[start_idx + 1..].iter().chain(&nodes[..start_idx]) {
        if n.is_on_curve() {
            segs.push(Segment {
                start: prev,
                offs: std::mem::take(&mut offs),
                end: n.pt,
                kind: BaseNodeKind::from(n.node_type),
            });
            prev = n.pt;
        } else {
            offs.push(n.pt);
        }
    }
    segs.push(Segment {
        start: prev,
        offs,
        end: first.pt,
        kind: BaseNodeKind::from(first.node_type),
    });
    segs
}

fn build_converted_contour(
    segs: &[Segment],
    decisions: &[SegmentDecision],
    glyph_name: &str,
) -> Result<BezPath> {
    let last_idx = segs.len() - 1;
    let closing = decisions[last_idx];
    let mut builder = GlyphPathBuilder::new(segs.len() * 3);
    // First point: the contour start; its type is that of the closing segment.
    push_on(&mut builder, segs[0].start, closing.end_kind(), glyph_name)?;
    for (seg, &decision) in segs[..last_idx].iter().zip(&decisions[..last_idx]) {
        push_decided_offs(&mut builder, seg, decision, glyph_name)?;
        push_on(&mut builder, seg.end, decision.end_kind(), glyph_name)?;
    }
    // Closing segment: off-curves wrap at the end of the point list.
    push_decided_offs(&mut builder, &segs[last_idx], closing, glyph_name)?;
    builder
        .build()
        .map_err(|e| Error::Parse(format!("invalid path in '{glyph_name}': {e}")))
}

fn push_decided_offs(
    builder: &mut GlyphPathBuilder,
    seg: &Segment,
    decision: SegmentDecision,
    glyph_name: &str,
) -> Result<()> {
    match decision {
        SegmentDecision::Line => Ok(()),
        SegmentDecision::PassthroughQCurve => seg
            .offs
            .iter()
            .try_for_each(|&pt| push_node(builder, pt, BaseNodeKind::OffCurve, glyph_name)),
        SegmentDecision::Cubic(branch) => {
            push_branch_offs(builder, branch, seg.as_cubic(), glyph_name)
        }
        SegmentDecision::Split {
            dead_is_second,
            live_branch,
            dead_collinear,
        } => {
            let (h1, h2) = seg.as_cubic().subdivide();
            if dead_is_second {
                push_branch_offs(builder, live_branch, h1, glyph_name)?;
                push_on(builder, h1.p3, BaseNodeKind::QCurve, glyph_name)?;
                if !dead_collinear {
                    push_node(
                        builder,
                        q6p(retracted_handle(h2)),
                        BaseNodeKind::OffCurve,
                        glyph_name,
                    )?;
                }
            } else {
                if !dead_collinear {
                    push_node(
                        builder,
                        q6p(retracted_handle(h1)),
                        BaseNodeKind::OffCurve,
                        glyph_name,
                    )?;
                }
                push_on(builder, h1.p3, BaseNodeKind::QCurve, glyph_name)?;
                push_branch_offs(builder, live_branch, h2, glyph_name)?;
            }
            Ok(())
        }
    }
}

fn push_branch_offs(
    builder: &mut GlyphPathBuilder,
    branch: FittedBranch,
    c: CubicBez,
    glyph_name: &str,
) -> Result<()> {
    let pts: &[Point] = match branch {
        FittedBranch::Line => &[],
        // Degenerate masters (e.g. parallel tangents in a collapsed master) collapse onto the end.
        FittedBranch::Q1 => &[q1_offs(c).unwrap_or(c.p3)],
        FittedBranch::K2 => &k_offs(c, K_TANGENT),
        FittedBranch::C2 => &k_offs(c, K_CU2QU),
        FittedBranch::C4 => &cu2qu4_offs(c),
    };
    pts.iter()
        .try_for_each(|&pt| push_node(builder, q6p(pt), BaseNodeKind::OffCurve, glyph_name))
}

fn push_on(
    builder: &mut GlyphPathBuilder,
    pt: Point,
    kind: BaseNodeKind,
    glyph_name: &str,
) -> Result<()> {
    push_node(builder, q6p(pt), kind, glyph_name)
}

fn decide_segment_column(
    segs: &[Vec<Segment>],
    seg_idx: usize,
    upem_scale: f64,
) -> SegmentDecision {
    if segs.iter().all(|s| s[seg_idx].kind == BaseNodeKind::Line) {
        return SegmentDecision::Line;
    }
    if segs.iter().all(|s| s[seg_idx].is_quadratic()) {
        return SegmentDecision::PassthroughQCurve;
    }
    let cubics = segs.iter().map(|s| s[seg_idx].as_cubic());
    let live = cubics.clone().filter(|&c| !is_zero(c));
    if let Some(branch) = decide_simple(&live, upem_scale) {
        return SegmentDecision::Cubic(branch);
    }
    if live.clone().any(has_single_retracted_handle) {
        return decide_split(cubics, upem_scale);
    }
    SegmentDecision::Cubic(decide_cu2qu(live, upem_scale))
}

fn decide_split(
    cubics: impl Iterator<Item = CubicBez> + Clone,
    upem_scale: f64,
) -> SegmentDecision {
    let (end_retracted, start_retracted) =
        cubics.clone().fold((0usize, 0usize), |(end, start), c| {
            let p01 = c.p0 == c.p1;
            let p23 = c.p2 == c.p3;
            (
                end + usize::from(p23 && !p01),
                start + usize::from(p01 && !p23),
            )
        });
    let dead_is_second = end_retracted >= start_retracted;
    let live_halves = cubics
        .clone()
        .map(move |c| {
            let (h1, h2) = c.subdivide();
            if dead_is_second { h1 } else { h2 }
        })
        .filter(|&c| !is_zero(c));
    let live_branch = decide_simple(&live_halves, upem_scale)
        .unwrap_or_else(|| decide_cu2qu(live_halves, upem_scale));
    let dead_collinear = cubics
        .map(move |c| {
            let (h1, h2) = c.subdivide();
            if dead_is_second { h2 } else { h1 }
        })
        .filter(|&c| !is_zero(c))
        .all(is_collinear);
    SegmentDecision::Split {
        dead_is_second,
        live_branch,
        dead_collinear,
    }
}

fn decide_simple(
    live: &(impl Iterator<Item = CubicBez> + Clone),
    upem_scale: f64,
) -> Option<FittedBranch> {
    if live.clone().all(is_collinear) {
        return Some(FittedBranch::Line);
    }
    if live.clone().all(|c| q1_fits(c, TOL_Q1 * upem_scale)) {
        return Some(FittedBranch::Q1);
    }
    if live
        .clone()
        .all(|c| quad2_fits(c, K_TANGENT, TOL_K2 * upem_scale))
    {
        return Some(FittedBranch::K2);
    }
    None
}

fn decide_cu2qu(live: impl Iterator<Item = CubicBez>, upem_scale: f64) -> FittedBranch {
    if live
        .into_iter()
        .all(|c| quad2_fits(c, K_CU2QU, TOL_C2 * upem_scale))
    {
        FittedBranch::C2
    } else {
        FittedBranch::C4
    }
}

fn retracted_handle(c: CubicBez) -> Point {
    if c.p2 == c.p3 {
        c.p0.lerp(c.p1, K_RETRACTED)
    } else {
        c.p3.lerp(c.p2, K_RETRACTED)
    }
}

fn is_zero(c: CubicBez) -> bool {
    c.p1 == c.p0 && c.p2 == c.p0 && c.p3 == c.p0
}

fn is_collinear(c: CubicBez) -> bool {
    let v = c.p3 - c.p0;
    (c.p1 - c.p0).cross(v).abs() < 1e-9 && (c.p2 - c.p0).cross(v).abs() < 1e-9
}

fn has_single_retracted_handle(c: CubicBez) -> bool {
    (c.p0 == c.p1) != (c.p2 == c.p3)
}

fn q1_offs(c: CubicBez) -> Option<Point> {
    if (c.p1 - c.p0).cross(c.p2 - c.p3).abs() <= 1e-9 {
        return None;
    }
    let e = Line::new(c.p3, c.p2).crossing_point(Line::new(c.p0, c.p1))?;
    Some((2.0 * c.p2.to_vec2() - e.to_vec2()).to_point())
}

fn k_offs(c: CubicBez, k: f64) -> [Point; 2] {
    [c.p0.lerp(c.p1, k), c.p3.lerp(c.p2, k)]
}

fn cu2qu4_offs(c: CubicBez) -> [Point; 4] {
    let (h1, h2) = c.subdivide();
    let [q0, q1] = k_offs(h1, K_CU2QU);
    let [q2, q3] = k_offs(h2, K_CU2QU);
    [q0, q1, q2, q3]
}

fn q1_fits(c: CubicBez, tol: f64) -> bool {
    q1_offs(c).is_some_and(|q| piece_fits(c, c.p0, q, c.p3, tol))
}

fn quad2_fits(c: CubicBez, k: f64, tol: f64) -> bool {
    let [q0, q1] = k_offs(c, k);
    let (a, b) = c.subdivide();
    let mid = q0.midpoint(q1);
    piece_fits(a, c.p0, q0, mid, tol) && piece_fits(b, mid, q1, c.p3, tol)
}

/// cu2qu-style check: does the quadratic piece `(a, q, b)` stay within `tol` of `part`?
fn piece_fits(part: CubicBez, a: Point, q: Point, b: Point, tol: f64) -> bool {
    let e1 = a.lerp(q, 2.0 / 3.0);
    let e2 = b.lerp(q, 2.0 / 3.0);
    fit_inside(part.p0 - a, part.p1 - e1, part.p2 - e2, part.p3 - b, tol, 0)
}

fn fit_inside(p0: Vec2, p1: Vec2, p2: Vec2, p3: Vec2, tol: f64, depth: u32) -> bool {
    if p2.hypot() <= tol && p1.hypot() <= tol {
        return true;
    }
    let mid = (p0 + 3.0 * (p1 + p2) + p3) * 0.125;
    let mid_len = mid.hypot();
    if mid_len.is_nan() || mid_len > tol {
        return false;
    }
    if depth > 24 {
        return true;
    }
    let d3 = (p3 + p2 - p1 - p0) * 0.125;
    fit_inside(p0, (p0 + p1) * 0.5, mid - d3, mid, tol, depth + 1)
        && fit_inside(mid, mid + d3, (p2 + p3) * 0.5, p3, tol, depth + 1)
}

/// Stack-allocated UTF-8 scratch buffer for zero-heap-allocation float formatting.
struct StackBuf {
    buf: [u8; 32],
    len: usize,
}

impl StackBuf {
    fn new() -> Self {
        Self {
            buf: [0; 32],
            len: 0,
        }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or_default()
    }
}

impl std::fmt::Write for StackBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        let end = self.len + bytes.len();
        let Some(dst) = self.buf.get_mut(self.len..end) else {
            return Err(std::fmt::Error);
        };
        dst.copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }
}

/// UFO coordinates are written with 6 significant digits (`%.6g`).
fn q6(v: f64) -> f64 {
    if v.fract() == 0.0 {
        return v;
    }
    let mut buf = StackBuf::new();
    if write!(buf, "{v:.5e}").is_ok() {
        buf.as_str().parse().unwrap_or(v)
    } else {
        v
    }
}

fn q6p(p: Point) -> Point {
    Point::new(q6(p.x), q6(p.y))
}

#[cfg(test)]
mod tests {
    use super::q6;

    #[test]
    fn q6_matches_format_scientific_rounding() {
        for v in [
            0.0,
            -0.0,
            42.0,
            -100.0,
            1.234_567_89,
            -987.654_321,
            1e-7,
            1.234_565e12,
            0.000_123_456_7,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let expected = if v.fract() == 0.0 {
                v
            } else {
                format!("{v:.5e}").parse().unwrap_or(v)
            };
            assert_eq!(q6(v).to_bits(), expected.to_bits(), "mismatch for {v}");
        }
    }
}
