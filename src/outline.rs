//! Glyph outlines: read from the source, converted to quadratics, and blended into masters.

mod curves;

use crate::{Error, Result};
use fontir::error::PathConversionError;
use fontir::ir::{GlyphInstance, GlyphPathBuilder};
use glyphs_reader::{Font, FontMaster, Glyph, Layer, Node, NodeType, Shape};
use kurbo::{BezPath, Point};

/// How cubic curves become the quadratic ones of TrueType.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
pub enum CurveMode {
    /// Leave it to `fontc` (cu2qu), preserving exact floating-point coordinates and start points.
    #[default]
    Fontc,
    /// Keep end tangents and use fewer points, like fonts converted in the source editor.
    Builtin,
}

/// Whether `glyph` has open paths, or layers that do not belong to one master.
pub(crate) fn has_ignored_parts(glyph: &Glyph) -> bool {
    let is_open = |shape: &Shape| matches!(shape, Shape::Path(path) if !path.closed);
    !glyph.bracket_layers.is_empty()
        || (glyph.layers.iter()).any(|layer| !layer.is_master() || layer.shapes.iter().any(is_open))
}

/// How one master draws a glyph.
#[derive(Clone, Debug)]
pub(crate) struct Outline {
    width: f64,
    contours: Vec<Vec<Node>>,
}

impl Outline {
    /// Reads how each master of `font` draws a glyph; `None` if a master does not.
    pub(crate) fn read(font: &Font, glyph: &Glyph, curves: CurveMode) -> Result<Vec<Option<Self>>> {
        // Already-quadratic glyphs (no cubics) keep their pre-converted points unrounded.
        let round = curves == CurveMode::Builtin && !is_already_quadratic(font, glyph);
        let mut outlines = (font.masters.iter())
            .map(|master| {
                let Some(layer) = layer_of(glyph, master) else {
                    return Ok(None);
                };
                let mut contours = Vec::new();
                decompose(font, master, layer, round, &mut contours)?;
                let width = layer.width.into_inner();
                Ok(Some(Self { width, contours }))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut drawn: Vec<&mut Self> = outlines.iter_mut().flatten().collect();
        if !drawn.windows(2).all(|pair| pair[0].is_compatible(pair[1])) {
            return Err(Error::InvalidSource(format!(
                "the masters of '{}' are not compatible",
                glyph.name
            )));
        }
        let scale = f64::from(font.units_per_em) / curves::EM;
        for i in 0..drawn.first().map_or(0, |outline| outline.contours.len()) {
            let mut contour: Vec<_> = drawn.iter_mut().map(|o| &mut o.contours[i]).collect();
            match curves {
                CurveMode::Builtin => {
                    // One master decides for all, to keep them compatible.
                    let start = contour.last().map_or(0, |nodes| start_of(nodes));
                    for nodes in &mut contour {
                        nodes.rotate_left(start);
                    }
                    curves::convert(&mut contour, scale);
                }
                CurveMode::Fontc => {
                    // Matches `glyphs2fontir`: Glyphs stores a closed contour's start node last,
                    // except for implied all-off-curve quadratic contours.
                    if contour
                        .first()
                        .is_some_and(|nodes| nodes.iter().any(Node::is_on_curve))
                    {
                        for nodes in &mut contour {
                            nodes.rotate_right(1);
                        }
                    }
                }
            }
        }
        Ok(outlines)
    }

    /// Whether both have the same contour count and sequence of node kinds.
    fn is_compatible(&self, other: &Self) -> bool {
        self.contours.len() == other.contours.len()
            && self.contours.iter().zip(&other.contours).all(|(a, b)| {
                a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|(x, y)| NodeKind::from(x.node_type) == NodeKind::from(y.node_type))
            })
    }

    /// Adds up the drawings of `masters` by weight; `None` if one of them is missing.
    pub(crate) fn blend(masters: &[Option<Self>], weights: &[(usize, f64)]) -> Option<Self> {
        let parts = (weights.iter())
            .map(|&(master, weight)| Some((masters[master].as_ref()?, weight)))
            .collect::<Option<Vec<_>>>()?;
        let mut blend = parts.first()?.0.clone();
        blend.width = parts.iter().map(|(part, weight)| part.width * weight).sum();
        for (c, contour) in blend.contours.iter_mut().enumerate() {
            for (n, node) in contour.iter_mut().enumerate() {
                node.pt = (parts.iter()).fold(Point::ZERO, |sum, (part, weight)| {
                    sum + part.contours[c][n].pt.to_vec2() * *weight
                });
            }
        }
        Some(blend)
    }

    pub(crate) fn to_ir(&self) -> std::result::Result<GlyphInstance, PathConversionError> {
        Ok(GlyphInstance {
            width: self.width,
            contours: (self.contours.iter())
                .map(|c| to_path(c))
                .collect::<std::result::Result<_, _>>()?,
            ..GlyphInstance::default()
        })
    }
}

/// Whether `glyph` (including its components) has quadratic curves and no cubics.
fn is_already_quadratic(font: &Font, glyph: &Glyph) -> bool {
    fn visit<'a>(
        font: &'a Font,
        glyph: &'a Glyph,
        seen: &mut Vec<&'a str>,
        has_quad: &mut bool,
    ) -> bool {
        for shape in glyph
            .layers
            .iter()
            .filter(|layer| layer.is_master())
            .flat_map(|layer| &layer.shapes)
        {
            match shape {
                Shape::Path(path) if path.closed => {
                    for node in &path.nodes {
                        match node.node_type {
                            NodeType::Curve | NodeType::CurveSmooth => return true,
                            NodeType::QCurve | NodeType::QCurveSmooth => *has_quad = true,
                            _ => {}
                        }
                    }
                }
                Shape::Component(component) => {
                    if seen.is_empty() {
                        seen.push(glyph.name.as_str());
                    }
                    if !seen.contains(&component.name.as_str())
                        && let Some(base) = font.glyphs.get(&component.name)
                    {
                        seen.push(base.name.as_str());
                        if visit(font, base, seen, has_quad) {
                            return true;
                        }
                    }
                }
                _ => {}
            }
        }
        false
    }
    let mut seen = Vec::new();
    let mut has_quad = false;
    let has_cubic = visit(font, glyph, &mut seen, &mut has_quad);
    has_quad && !has_cubic
}

fn layer_of<'a>(glyph: &'a Glyph, master: &FontMaster) -> Option<&'a Layer> {
    (glyph.layers.iter()).find(|layer| layer.is_master() && layer.layer_id == master.id)
}

/// Collects the closed contours of `layer` and its components.
fn decompose(
    font: &Font,
    master: &FontMaster,
    layer: &Layer,
    round: bool,
    contours: &mut Vec<Vec<Node>>,
) -> Result<()> {
    for shape in &layer.shapes {
        match shape {
            Shape::Path(path) if path.closed && !path.nodes.is_empty() => {
                let mut nodes = path.nodes.clone();
                if round {
                    // Source editors do this before they convert curves.
                    nodes.iter_mut().for_each(|node| node.pt = node.pt.round());
                }
                contours.push(nodes);
            }
            Shape::Path(_) => {}
            Shape::Component(component) => {
                let base = (font.glyphs.get(&component.name))
                    .and_then(|glyph| layer_of(glyph, master))
                    .ok_or_else(|| {
                        Error::InvalidSource(format!(
                            "component '{}' is not drawn in master '{}'",
                            component.name, master.name
                        ))
                    })?;
                let start = contours.len();
                decompose(font, master, base, round, contours)?;
                for node in contours[start..].iter_mut().flatten() {
                    node.pt = component.transform * node.pt;
                }
            }
        }
    }
    Ok(())
}

/// Index of the node that a contour starts from in `CurveMode::Builtin`.
///
/// It is the last on-curve point when the list starts in the middle of a curve. A list from a line
/// to a curve does not tell whether it starts at its first or last node. Editors start from the
/// lowest, then leftmost, point, so take the last node if that is the one.
fn start_of(nodes: &[Node]) -> usize {
    let is_line = |node: &Node| matches!(node.node_type, NodeType::Line | NodeType::LineSmooth);
    let last = nodes.len() - 1;
    if !nodes[0].is_on_curve() {
        return nodes.iter().rposition(Node::is_on_curve).unwrap_or(0);
    }
    if !is_line(&nodes[0]) || !nodes[last].is_on_curve() || is_line(&nodes[last]) {
        return 0;
    }
    let lowest = (nodes.iter().filter(|node| node.is_on_curve()))
        .min_by(|a, b| a.pt.y.total_cmp(&b.pt.y).then(a.pt.x.total_cmp(&b.pt.x)));
    if lowest.is_some_and(|node| node.pt == nodes[last].pt) {
        last
    } else {
        0
    }
}

/// Segment/point kind used for master compatibility checks.
///
/// Smooth and corner variants of the same segment kind emit identical path commands and are
/// compatible across masters, whereas cubic, quadratic, line, and off-curve nodes are not.
#[derive(Clone, Copy, Eq, PartialEq)]
enum NodeKind {
    Line,
    Curve,
    QCurve,
    OffCurve,
}

impl From<NodeType> for NodeKind {
    fn from(node_type: NodeType) -> Self {
        match node_type {
            NodeType::Line | NodeType::LineSmooth => Self::Line,
            NodeType::Curve | NodeType::CurveSmooth => Self::Curve,
            NodeType::QCurve | NodeType::QCurveSmooth => Self::QCurve,
            NodeType::OffCurve => Self::OffCurve,
        }
    }
}

fn to_path(nodes: &[Node]) -> std::result::Result<BezPath, PathConversionError> {
    let mut path = GlyphPathBuilder::new(nodes.len());
    for node in nodes {
        match node.node_type {
            NodeType::Line | NodeType::LineSmooth => path.line_to(node.pt),
            NodeType::Curve | NodeType::CurveSmooth => path.curve_to(node.pt),
            NodeType::QCurve | NodeType::QCurveSmooth => path.qcurve_to(node.pt),
            NodeType::OffCurve => path.offcurve(node.pt),
        }?;
    }
    // `fontc` keeps all masters of all glyphs, so the spare capacity of the builder adds up.
    let mut elements = path.build()?.into_elements();
    elements.shrink_to_fit();
    Ok(BezPath::from_vec(elements))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{closed, font, glyph, squares};

    const SQUARE: &str = "(0,0,l),(100,0,l),(100,100,l),(0,100,l)";

    /// Points of the contours that `glyph` has in the default master.
    fn read_with(glyphs: &[String], name: &str, mode: CurveMode) -> Result<Vec<Vec<(f64, f64)>>> {
        let font = font(glyphs);
        let outlines = Outline::read(&font, &font.glyphs[name], mode)?;
        let points = |nodes: &Vec<Node>| nodes.iter().map(|node| node.pt.into()).collect();
        Ok(outlines[0]
            .as_ref()
            .unwrap()
            .contours
            .iter()
            .map(points)
            .collect())
    }

    #[test]
    fn fontc_preserves_fractional_coords_while_builtin_rounds() {
        let icon = "\
{ closed = 0; nodes = ((0,0,l),(9,9,l)); },
{ closed = 1; nodes = ((0.4,0,l),(99.6,0,l),(50,50.5,l)); },
{ ref = dot; pos = (100,0); scale = (0.5,0.5); }";
        let glyphs = [
            glyph("dot", 0, [&closed(SQUARE); 3]),
            glyph("icon", 0, [icon; 3]),
        ];
        // Fontc preserves exact fractional coords and rotates Glyphs closed contour right by 1.
        assert_eq!(
            read_with(&glyphs, "icon", CurveMode::Fontc).unwrap(),
            [
                vec![(50.0, 50.5), (0.4, 0.0), (99.6, 0.0)],
                vec![(100.0, 50.0), (100.0, 0.0), (150.0, 0.0), (150.0, 50.0)],
            ]
        );
        // Builtin applies rounding and FontLab start-point convention.
        assert_eq!(
            read_with(&glyphs, "icon", CurveMode::Builtin).unwrap(),
            [
                vec![(0.0, 0.0), (100.0, 0.0), (50.0, 51.0)],
                vec![(100.0, 0.0), (150.0, 0.0), (150.0, 50.0), (100.0, 50.0)],
            ]
        );
    }

    #[test]
    fn builtin_skips_rounding_already_quadratic_glyphs() {
        let quad = closed("(100.25,100.75,l),(200.5,300.5,o),(300.25,200.75,q)");
        let glyphs = [
            glyph("quad", 0, [&quad; 3]),
            glyph("quad_comp", 0, ["{ ref = quad; }"; 3]),
        ];
        let expected = [vec![(100.25, 100.75), (200.5, 300.5), (300.25, 200.75)]];
        assert_eq!(
            read_with(&glyphs, "quad", CurveMode::Builtin).unwrap(),
            expected
        );
        assert_eq!(
            read_with(&glyphs, "quad_comp", CurveMode::Builtin).unwrap(),
            expected
        );
    }

    #[test]
    fn builtin_starts_contours_where_editors_do() {
        for (nodes, start) in [
            // In the middle of a curve.
            (
                "(0,60,o),(40,100,o),(100,100,c),(100,0,l),(0,0,l)",
                (0.0, 0.0),
            ),
            // Between a curve and a line, at the lowest point.
            (
                "(100,0,l),(100,60,o),(60,100,o),(0,100,c),(0,0,l),(50,-9,o),(50,-9,o),(60,-10,c)",
                (60.0, -10.0),
            ),
            ("(100,0,l),(100,60,o),(60,100,o),(0,100,c)", (100.0, 0.0)),
            // Between lines.
            ("(100,100,l),(0,100,l),(0,0,l)", (100.0, 100.0)),
        ] {
            let glyphs = [glyph("icon", 0, [&closed(nodes); 3])];
            assert_eq!(
                read_with(&glyphs, "icon", CurveMode::Builtin).unwrap()[0][0],
                start,
                "{nodes}"
            );
        }
    }

    #[test]
    fn rejects_masters_that_cannot_be_interpolated() {
        let square = closed(SQUARE);
        let triangle = closed("(0,0,l),(100,0,l),(50,50,l)");
        let icon = glyph("icon", 0, [&square, &square, &triangle]);
        let error = read_with(&[icon], "icon", CurveMode::Fontc).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the masters of 'icon' are not compatible"
        );

        let icon = glyph("icon", 0, ["{ ref = dot; }"; 3]);
        let error = read_with(&[icon], "icon", CurveMode::Fontc).unwrap_err();
        assert_eq!(
            error.to_string(),
            "component 'dot' is not drawn in master 'Regular'"
        );
    }

    #[test]
    fn rejects_mixed_curve_kinds_and_allows_smooth_variants() {
        let cubic = closed("(0,0,l),(33,0,o),(66,100,o),(100,100,c)");
        let quad = closed("(0,0,l),(33,0,o),(66,100,o),(100,100,q)");
        let mixed_curve = glyph("icon", 0, [&cubic, &cubic, &quad]);
        for mode in [CurveMode::Fontc, CurveMode::Builtin] {
            let error = read_with(std::slice::from_ref(&mixed_curve), "icon", mode).unwrap_err();
            assert_eq!(
                error.to_string(),
                "the masters of 'icon' are not compatible"
            );
        }

        let lines = closed("(0,0,l),(100,0,l),(50,50,l)");
        let qline = closed("(0,0,l),(100,0,l),(50,50,q)");
        let mixed_line = glyph("icon", 0, [&lines, &lines, &qline]);
        let error = read_with(&[mixed_line], "icon", CurveMode::Fontc).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the masters of 'icon' are not compatible"
        );

        let cubic_smooth = closed("(0,0,ls),(33,0,o),(66,100,o),(100,100,cs)");
        let smooth_cubic = glyph("icon", 0, [&cubic, &cubic_smooth, &cubic]);
        for mode in [CurveMode::Fontc, CurveMode::Builtin] {
            read_with(std::slice::from_ref(&smooth_cubic), "icon", mode).unwrap();
        }

        let quad_smooth = closed("(0,0,ls),(33,0,o),(66,100,o),(100,100,qs)");
        let smooth_quad = glyph("icon", 0, [&quad, &quad_smooth, &quad]);
        for mode in [CurveMode::Fontc, CurveMode::Builtin] {
            read_with(std::slice::from_ref(&smooth_quad), "icon", mode).unwrap();
        }
    }

    #[test]
    fn notices_ignored_parts() {
        let is_noticed = |icon: String| has_ignored_parts(&font(&[icon]).glyphs["icon"]);
        let square = glyph("icon", 0, [&closed(SQUARE); 3]);
        assert!(!is_noticed(square.clone()));
        let open = "{ closed = 0; nodes = ((0,0,l),(9,9,l)); }";
        assert!(is_noticed(glyph("icon", 0, [open; 3])));
        for attributes in ["coordinates = (0, 550)", "axisRules = ({}, { min = 600; })"] {
            let layer = format!(
                "layers = ({{ associatedMasterId = regular; attr = {{ {attributes}; }}; \
                 layerId = extra; shapes = (); width = 0; }}, "
            );
            assert!(
                is_noticed(square.replace("layers = (", &layer)),
                "{attributes}"
            );
        }
    }

    #[test]
    fn blends_masters() {
        let font = font(&squares(&["icon"]));
        let outlines = Outline::read(&font, &font.glyphs["icon"], CurveMode::Fontc).unwrap();
        let blend = Outline::blend(&outlines, &[(0, -0.5), (1, 0.5), (2, 1.0)]).unwrap();
        assert_eq!(blend.width, 1000.0);
        // Rotated right by 1 in Fontc mode: node 3 is (size, size) (was index 2 before rotation).
        assert_eq!(blend.contours[0][3].pt, Point::new(450.0, 450.0));

        let missing = [outlines[0].clone(), None];
        assert!(Outline::blend(&missing, &[(0, 0.5), (1, 0.5)]).is_none());
    }
}
