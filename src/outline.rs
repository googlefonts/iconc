//! Glyph outlines: read from the source and blended into masters.

use crate::{Error, Result};
use fontir::error::PathConversionError;
use fontir::ir::{GlyphInstance, GlyphPathBuilder};
use glyphs_reader::{Font, FontMaster, Glyph, Layer, Node, NodeType, Shape};
use kurbo::{BezPath, Point};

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
    pub(crate) fn read(font: &Font, glyph: &Glyph) -> Result<Vec<Option<Self>>> {
        let mut outlines = (font.masters.iter())
            .map(|master| {
                let Some(layer) = layer_of(glyph, master) else {
                    return Ok(None);
                };
                let mut contours = Vec::new();
                decompose(font, master, layer, &mut contours)?;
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
        // Matches `glyphs2fontir`: Glyphs stores a closed contour's start node last, except for
        // implied all-off-curve quadratic contours.
        for nodes in drawn.iter_mut().flat_map(|outline| &mut outline.contours) {
            if nodes.iter().any(Node::is_on_curve) {
                nodes.rotate_right(1);
            }
        }
        Ok(outlines)
    }

    /// Whether both have the same sequence of on-curve and off-curve points.
    fn is_compatible(&self, other: &Self) -> bool {
        let points = |outline: &Self| -> Vec<Vec<bool>> {
            let is_on_curve = |contour: &Vec<Node>| contour.iter().map(Node::is_on_curve).collect();
            outline.contours.iter().map(is_on_curve).collect()
        };
        points(self) == points(other)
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

fn layer_of<'a>(glyph: &'a Glyph, master: &FontMaster) -> Option<&'a Layer> {
    (glyph.layers.iter()).find(|layer| layer.is_master() && layer.layer_id == master.id)
}

/// Collects the closed contours of `layer` and its components.
fn decompose(
    font: &Font,
    master: &FontMaster,
    layer: &Layer,
    contours: &mut Vec<Vec<Node>>,
) -> Result<()> {
    for shape in &layer.shapes {
        match shape {
            Shape::Path(path) if path.closed && !path.nodes.is_empty() => {
                contours.push(path.nodes.clone());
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
                decompose(font, master, base, contours)?;
                for node in contours[start..].iter_mut().flatten() {
                    node.pt = component.transform * node.pt;
                }
            }
        }
    }
    Ok(())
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
    fn read(glyphs: &[String], name: &str) -> Result<Vec<Vec<(f64, f64)>>> {
        let font = font(glyphs);
        let outlines = Outline::read(&font, &font.glyphs[name])?;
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
    fn preserves_fractional_coords() {
        let icon = "\
{ closed = 0; nodes = ((0,0,l),(9,9,l)); },
{ closed = 1; nodes = ((0.4,0,l),(99.6,0,l),(50,50.5,l)); },
{ ref = dot; pos = (100,0); scale = (0.5,0.5); }";
        let glyphs = [
            glyph("dot", 0, [&closed(SQUARE); 3]),
            glyph("icon", 0, [icon; 3]),
        ];
        // The start node of a closed contour comes last in a Glyphs source.
        assert_eq!(
            read(&glyphs, "icon").unwrap(),
            [
                vec![(50.0, 50.5), (0.4, 0.0), (99.6, 0.0)],
                vec![(100.0, 50.0), (100.0, 0.0), (150.0, 0.0), (150.0, 50.0)],
            ]
        );
    }

    #[test]
    fn keeps_quadratic_curves() {
        let quad = closed("(100,100,l),(200,300,o),(300,200,q)");
        // Without on-curve points, no node is the start of the contour.
        let circle = closed("(0,0,o),(9,0,o),(9,9,o),(0,9,o)");
        let shapes = format!("{quad}, {circle}");
        let font = font(&[glyph("icon", 0, [&shapes; 3])]);
        let outlines = Outline::read(&font, &font.glyphs["icon"]).unwrap();
        let contours = outlines[0].as_ref().unwrap().to_ir().unwrap().contours;
        let paths: Vec<String> = contours.iter().map(BezPath::to_svg).collect();
        assert_eq!(
            paths,
            [
                "M300,200 L100,100 Q200,300 300,200 Z",
                "M0,4.5 Q0,0 4.5,0 Q9,0 9,4.5 Q9,9 4.5,9 Q0,9 0,4.5 Z",
            ]
        );
    }

    #[test]
    fn rejects_masters_that_cannot_be_interpolated() {
        let square = closed(SQUARE);
        let triangle = closed("(0,0,l),(100,0,l),(50,50,l)");
        let icon = glyph("icon", 0, [&square, &square, &triangle]);
        let error = read(&[icon], "icon").unwrap_err();
        assert_eq!(
            error.to_string(),
            "the masters of 'icon' are not compatible"
        );

        let icon = glyph("icon", 0, ["{ ref = dot; }"; 3]);
        let error = read(&[icon], "icon").unwrap_err();
        assert_eq!(
            error.to_string(),
            "component 'dot' is not drawn in master 'Regular'"
        );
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
        let outlines = Outline::read(&font, &font.glyphs["icon"]).unwrap();
        let blend = Outline::blend(&outlines, &[(0, -0.5), (1, 0.5), (2, 1.0)]).unwrap();
        assert_eq!(blend.width, 1000.0);
        // The start node moved to the front, so node 3 is (size, size).
        assert_eq!(blend.contours[0][3].pt, Point::new(450.0, 450.0));

        let missing = [outlines[0].clone(), None];
        assert!(Outline::blend(&missing, &[(0, 0.5), (1, 0.5)]).is_none());
    }
}
