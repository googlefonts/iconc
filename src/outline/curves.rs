//! Cubic to quadratic conversion that keeps the end tangents ([`CurveMode::Builtin`]).
//!
//! A segment gets the same points in every master. They are the first of these to fit all of them:
//! * none, for a straight line;
//! * one, at `2·P2 − E`, where `E` is the crossing of the end tangents;
//! * two, at 0.7546 of the handles;
//! * if a handle is retracted into its end point, one at 0.88 of the handle for that half of the
//!   curve, and any of the other choices for the other half;
//! * two at 0.75 of the handles, or else four, like cu2qu.
//!
//! [`CurveMode::Builtin`]: super::CurveMode::Builtin

use glyphs_reader::{Node, NodeType};
use kurbo::{CubicBez, Line, ParamCurve, Point, Vec2};

/// The em size that the tolerances are for.
pub(super) const EM: f64 = 960.0;
const ONE_POINT_TOLERANCE: f64 = 5.0408;
const TWO_POINT_TOLERANCE: f64 = 3.235;
const CU2QU_TOLERANCE: f64 = 3.2982;

const TWO_POINT_RATIO: f64 = 0.7546;
const CU2QU_RATIO: f64 = 0.75;
const RETRACTED_RATIO: f64 = 0.88;

/// Off-curve points that approximate a cubic.
#[derive(Clone, Copy)]
enum Fit {
    Line,
    One,
    /// At this ratio of the handles.
    Two(f64),
    Four,
}

impl Fit {
    /// Finds the fit for all `curves` that keeps their tangents, if there is one.
    fn tangent(curves: &[CubicBez], scale: f64) -> Option<Self> {
        let choices = [
            (Self::Line, 0.0),
            (Self::One, ONE_POINT_TOLERANCE),
            (Self::Two(TWO_POINT_RATIO), TWO_POINT_TOLERANCE),
        ];
        (choices.into_iter())
            .find(|(fit, tolerance)| fit.is_within(curves, tolerance * scale))
            .map(|(fit, _)| fit)
    }

    fn cu2qu(curves: &[CubicBez], scale: f64) -> Self {
        let two = Self::Two(CU2QU_RATIO);
        if two.is_within(curves, CU2QU_TOLERANCE * scale) {
            two
        } else {
            Self::Four
        }
    }

    fn is_within(self, curves: &[CubicBez], tolerance: f64) -> bool {
        curves.iter().all(|&curve| match self {
            Self::Line => is_straight(curve),
            Self::One => crossing_point(curve)
                .is_some_and(|point| quad_fits(curve, curve.p0, point, curve.p3, tolerance)),
            Self::Two(ratio) => {
                let [a, b] = on_handles(curve, ratio);
                let (first, second) = curve.subdivide();
                let middle = a.midpoint(b);
                quad_fits(first, curve.p0, a, middle, tolerance)
                    && quad_fits(second, middle, b, curve.p3, tolerance)
            }
            // There is nothing better.
            Self::Four => true,
        })
    }

    fn points(self, curve: CubicBez) -> Vec<Point> {
        match self {
            Self::Line => Vec::new(),
            // A master with parallel tangents has no crossing.
            Self::One => vec![crossing_point(curve).unwrap_or(curve.p3)],
            Self::Two(ratio) => on_handles(curve, ratio).to_vec(),
            Self::Four => {
                let (first, second) = curve.subdivide();
                [
                    on_handles(first, CU2QU_RATIO),
                    on_handles(second, CU2QU_RATIO),
                ]
                .concat()
            }
        }
    }
}

/// Converts the cubic segments of a contour, given as its nodes in every master.
pub(super) fn convert(contour: &mut [&mut Vec<Node>], scale: f64) {
    let is_cubic = |node: &Node| matches!(node.node_type, NodeType::Curve | NodeType::CurveSmooth);
    if !contour.iter().any(|nodes| nodes.iter().any(is_cubic)) {
        return;
    }
    // With the start point repeated at the end, each segment is a slice between on-curve points.
    let closed: Vec<Vec<Node>> = (contour.iter())
        .map(|nodes| nodes.iter().chain(nodes.first()).copied().collect())
        .collect();
    let on_curve: Vec<usize> = (0..closed[0].len())
        .filter(|&i| closed[0][i].is_on_curve())
        .collect();
    for nodes in contour.iter_mut() {
        nodes.clear();
    }
    for ends in on_curve.windows(2) {
        let segment = closed.iter().map(|nodes| &nodes[ends[0]..=ends[1]]);
        let cubics: Option<Vec<CubicBez>> = (segment.clone())
            .map(|nodes| match nodes {
                [a, b, c, d] if is_cubic(d) => Some(CubicBez::new(a.pt, b.pt, c.pt, d.pt)),
                _ => None,
            })
            .collect();
        let converted = match cubics {
            Some(cubics) => convert_segment(&cubics, scale),
            None => segment.map(|nodes| nodes[1..].to_vec()).collect(),
        };
        for (nodes, converted) in contour.iter_mut().zip(converted) {
            nodes.extend(converted);
        }
    }
    for nodes in contour {
        nodes.rotate_right(1);
        for node in nodes.iter_mut() {
            node.pt = Point::new(six_digits(node.pt.x), six_digits(node.pt.y));
        }
    }
}

/// The nodes that follow the start point of a segment, given as its cubic in every master.
fn convert_segment(cubics: &[CubicBez], scale: f64) -> Vec<Vec<Node>> {
    let visible = visible(cubics);
    let fit = match Fit::tangent(&visible, scale) {
        Some(fit) => fit,
        None if visible.iter().any(|c| (c.p0 == c.p1) != (c.p2 == c.p3)) => {
            return convert_halves(cubics, scale);
        }
        None => Fit::cu2qu(&visible, scale),
    };
    let end = if matches!(fit, Fit::Line) {
        NodeType::Line
    } else {
        NodeType::QCurve
    };
    (cubics.iter())
        .map(|&cubic| nodes(fit.points(cubic), cubic.p3, end).collect())
        .collect()
}

/// Splits a segment with a retracted handle, so that the handle only affects its own half.
fn convert_halves(cubics: &[CubicBez], scale: f64) -> Vec<Vec<Node>> {
    let at_end = cubics
        .iter()
        .filter(|c| c.p2 == c.p3 && c.p0 != c.p1)
        .count();
    let at_start = cubics
        .iter()
        .filter(|c| c.p0 == c.p1 && c.p2 != c.p3)
        .count();
    let at_end = at_end >= at_start;
    let (curved, retracted): (Vec<_>, Vec<_>) = (cubics.iter())
        .map(|cubic| {
            let (first, second) = cubic.subdivide();
            if at_end {
                (first, second)
            } else {
                (second, first)
            }
        })
        .unzip();
    let visible_curved = visible(&curved);
    let fit = (Fit::tangent(&visible_curved, scale))
        .unwrap_or_else(|| Fit::cu2qu(&visible_curved, scale));
    let is_line = Fit::Line.is_within(&visible(&retracted), 0.0);

    (curved.into_iter().zip(retracted))
        .map(|(curved, retracted)| {
            // The handle may be retracted in other masters only.
            let handle = if retracted.p2 == retracted.p3 {
                retracted.p0.lerp(retracted.p1, RETRACTED_RATIO)
            } else {
                retracted.p3.lerp(retracted.p2, RETRACTED_RATIO)
            };
            let handle = if is_line { Vec::new() } else { vec![handle] };
            let curved = nodes(fit.points(curved), curved.p3, NodeType::QCurve);
            let retracted = nodes(handle, retracted.p3, NodeType::QCurve);
            if at_end {
                curved.chain(retracted).collect()
            } else {
                retracted.chain(curved).collect()
            }
        })
        .collect()
}

fn nodes(off_curve: Vec<Point>, end: Point, end_type: NodeType) -> impl Iterator<Item = Node> {
    let node = |node_type| move |pt| Node { pt, node_type };
    (off_curve.into_iter().map(node(NodeType::OffCurve))).chain([node(end_type)(end)])
}

/// Leaves out masters where the segment is a single point, which anything fits.
fn visible(cubics: &[CubicBez]) -> Vec<CubicBez> {
    let is_point = |c: &CubicBez| c.p1 == c.p0 && c.p2 == c.p0 && c.p3 == c.p0;
    cubics.iter().filter(|c| !is_point(c)).copied().collect()
}

fn is_straight(c: CubicBez) -> bool {
    let chord = c.p3 - c.p0;
    (c.p1 - c.p0).cross(chord).abs() < 1e-9 && (c.p2 - c.p0).cross(chord).abs() < 1e-9
}

fn crossing_point(c: CubicBez) -> Option<Point> {
    if (c.p1 - c.p0).cross(c.p2 - c.p3).abs() <= 1e-9 {
        return None;
    }
    let crossing = Line::new(c.p3, c.p2).crossing_point(Line::new(c.p0, c.p1))?;
    Some((2.0 * c.p2.to_vec2() - crossing.to_vec2()).to_point())
}

fn on_handles(c: CubicBez, ratio: f64) -> [Point; 2] {
    [c.p0.lerp(c.p1, ratio), c.p3.lerp(c.p2, ratio)]
}

/// Whether the quadratic `a, b, c` stays within `tolerance` of `curve`, as in cu2qu.
fn quad_fits(curve: CubicBez, a: Point, b: Point, c: Point, tolerance: f64) -> bool {
    let (b1, b2) = (a.lerp(b, 2.0 / 3.0), c.lerp(b, 2.0 / 3.0));
    fits_inside(
        [curve.p0 - a, curve.p1 - b1, curve.p2 - b2, curve.p3 - c],
        tolerance,
        0,
    )
}

/// Whether a cubic stays within `tolerance` of the origin. `kurbo` has this too, but not public.
fn fits_inside([p0, p1, p2, p3]: [Vec2; 4], tolerance: f64, depth: u32) -> bool {
    if p2.hypot() <= tolerance && p1.hypot() <= tolerance {
        return true;
    }
    let middle = (p0 + 3.0 * (p1 + p2) + p3) * 0.125;
    let is_inside = middle.hypot() <= tolerance;
    if !is_inside || depth > 24 {
        return is_inside;
    }
    let slope = (p3 + p2 - p1 - p0) * 0.125;
    fits_inside(
        [p0, (p0 + p1) * 0.5, middle - slope, middle],
        tolerance,
        depth + 1,
    ) && fits_inside(
        [middle, middle + slope, (p2 + p3) * 0.5, p3],
        tolerance,
        depth + 1,
    )
}

/// Rounds like the UFO sources of fonts converted in the source editor (`%.6g`).
fn six_digits(value: f64) -> f64 {
    if value.fract() == 0.0 {
        return value;
    }
    format!("{value:.5e}").parse().unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Converts a contour of cubics that is closed by a line, given as its points in each master.
    fn convert_cubics(masters: &[&[(f64, f64)]]) -> Vec<Vec<Node>> {
        let mut contours: Vec<Vec<Node>> = (masters.iter())
            .map(|points| {
                (points.iter().enumerate())
                    .map(|(i, &pt)| Node {
                        pt: pt.into(),
                        node_type: match i {
                            0 => NodeType::Line,
                            i if i % 3 == 0 => NodeType::Curve,
                            _ => NodeType::OffCurve,
                        },
                    })
                    .collect()
            })
            .collect();
        convert(&mut contours.iter_mut().collect::<Vec<_>>(), 1.0);
        contours
    }

    /// The off-curve points of the first master, and the type of its last node.
    fn quadratics(masters: &[&[(f64, f64)]]) -> (Vec<(f64, f64)>, NodeType) {
        let contours = convert_cubics(masters);
        let kinds = |nodes: &Vec<Node>| nodes.iter().map(|node| node.node_type).collect::<Vec<_>>();
        assert!(
            contours
                .iter()
                .all(|nodes| kinds(nodes) == kinds(&contours[0]))
        );
        let off_curve = contours[0].iter().filter(|node| !node.is_on_curve());
        let last = contours[0].last().unwrap().node_type;
        (off_curve.map(|node| node.pt.into()).collect(), last)
    }

    /// A quarter of a circle.
    fn arc(radius: f64) -> [(f64, f64); 4] {
        let handle = 0.55 * radius;
        [
            (radius, 0.0),
            (radius, handle),
            (handle, radius),
            (0.0, radius),
        ]
    }

    #[test]
    fn uses_more_points_for_larger_curves() {
        let straight = [(0.0, 0.0), (10.0, 10.0), (20.0, 20.0), (90.0, 90.0)];
        assert_eq!(quadratics(&[&straight]), (vec![], NodeType::Line));
        assert_eq!(
            quadratics(&[&arc(10.0)]),
            (vec![(1.0, 10.0)], NodeType::QCurve)
        );
        let (points, _) = quadratics(&[&arc(100.0)]);
        assert_eq!(points, [(100.0, 41.503), (41.503, 100.0)]);
        let (points, _) = quadratics(&[&arc(900.0)]);
        assert_eq!(points.len(), 4);
    }

    #[test]
    fn uses_the_same_points_in_all_masters() {
        let (points, _) = quadratics(&[&arc(10.0), &arc(100.0)]);
        assert_eq!(points, [(10.0, 4.1503), (4.1503, 10.0)]);
        // A master where the curve is not visible does not matter.
        let point = [(5.0, 5.0); 4];
        let (points, _) = quadratics(&[&arc(10.0), &point]);
        assert_eq!(points, [(1.0, 10.0)]);
    }

    #[test]
    fn halves_curves_with_a_retracted_handle() {
        let end = [(0.0, 0.0), (0.0, 80.0), (100.0, 100.0), (100.0, 100.0)];
        let contours = convert_cubics(&[&end]);
        let kinds: Vec<NodeType> = contours[0].iter().map(|node| node.node_type).collect();
        assert_eq!(
            kinds,
            [
                NodeType::Line,
                NodeType::OffCurve,
                NodeType::OffCurve,
                NodeType::QCurve,
                NodeType::OffCurve,
                NodeType::QCurve,
            ]
        );
        assert_eq!(contours[0][3].pt, Point::new(50.0, 80.0));
        // A master without a retracted handle keeps its tangent at that end.
        let open = [(0.0, 0.0), (0.0, 80.0), (60.0, 100.0), (100.0, 100.0)];
        assert_eq!(
            convert_cubics(&[&end, &open])[1][4].pt,
            Point::new(82.4, 100.0)
        );
        // Mirrored, the points are the same.
        let start = [(100.0, 100.0), (100.0, 100.0), (0.0, 80.0), (0.0, 0.0)];
        let mirrored = convert_cubics(&[&start]);
        let points = |nodes: &[Node]| nodes.iter().map(|node| node.pt).collect::<Vec<_>>();
        let mut reversed = points(&mirrored[0]);
        reversed.reverse();
        assert_eq!(points(&contours[0]), reversed);
    }

    #[test]
    fn keeps_other_segments() {
        let node = |x: f64, y: f64, node_type| Node {
            pt: Point::new(x, y),
            node_type,
        };
        let mut contour = vec![
            node(0.0, 0.0, NodeType::Line),
            node(5.0, 5.0, NodeType::OffCurve),
            node(9.0, 0.0, NodeType::OffCurve),
            node(1234.5678, 0.0, NodeType::QCurveSmooth),
            node(1000.0, 0.0, NodeType::OffCurve),
            node(900.0, 0.0, NodeType::OffCurve),
            node(800.0, 0.0, NodeType::Curve),
        ];
        convert(&mut [&mut contour], 1.0);
        let nodes: Vec<_> = contour
            .iter()
            .map(|node| (node.pt.x, node.node_type))
            .collect();
        assert_eq!(
            nodes,
            [
                (0.0, NodeType::Line),
                (5.0, NodeType::OffCurve),
                (9.0, NodeType::OffCurve),
                (1234.57, NodeType::QCurveSmooth),
                (800.0, NodeType::Line),
            ]
        );
    }
}
