/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fill-only SVG hit testing.
//!
//! Maps a point (in the root viewport's CSS-pixel space, relative to the SVG
//! element's top-left) back through the root/nested `viewBox` and per-node
//! transforms, then walks the tree topmost-first looking for the first shape
//! whose fill contains the point. Returns that shape's
//! [`SvgNode::source_node`] (an `OpaqueNode.0` address) so the layout layer can
//! turn it back into a DOM node for `:hover` / pointer-event dispatch.

use euclid::{Point2D, Transform2D};
use kurbo::Shape as _;
use webrender_api::units::{LayoutPoint, LayoutSize};

use crate::model::document::{SvgTree, ViewBox};
use crate::model::element::{Container, SvgNode, SvgTag};
use crate::model::style::FillRule;
use crate::model::style::paint::{LineCap, LineJoin};
use crate::render::renderer::transform::compute_transform_matrix;
use crate::render::traversal::compute_viewbox_transform;

/// Hit-test `point` (CSS px, relative to the root SVG viewport origin) against
/// `tree`, returning the first fill-hit node's [`SvgNode::source_node`].
pub fn hit_test_svg_tree(
    tree: &SvgTree,
    point: LayoutPoint,
    size: LayoutSize,
) -> Option<usize> {
    let point = Point2D::new(point.x, point.y);
    let point = apply_root_viewbox_inverse(tree, point, size)?;
    hit_test_node(&tree.root, point)
}

/// Map `point` from root viewport space back into the root `viewBox` user
/// space. With no `viewBox`, the two spaces coincide.
fn apply_root_viewbox_inverse(
    tree: &SvgTree,
    point: Point2D<f32, ()>,
    size: LayoutSize,
) -> Option<Point2D<f32, ()>> {
    let Some(vb) = &tree.viewport.view_box else {
        return Some(point);
    };
    let (sx, sy, ox, oy) = compute_viewbox_transform(
        vb.width.get(),
        vb.height.get(),
        size.width,
        size.height,
        tree.viewport.aspect_ratio.as_ref(),
    );
    Some(viewbox_to_viewport(vb, sx, sy, ox, oy).inverse()?.transform_point(point))
}

/// The `viewBox` → viewport transform used by the renderer:
/// `T(-min) · S(s) · T(o)` maps user space → viewport space.
fn viewbox_to_viewport(
    vb: &ViewBox,
    sx: f32,
    sy: f32,
    ox: f32,
    oy: f32,
) -> Transform2D<f32, (), ()> {
    let t1 = Transform2D::<f32, (), ()>::translation(-vb.min_x.get(), -vb.min_y.get());
    let s = Transform2D::<f32, (), ()>::scale(sx, sy);
    let t2 = Transform2D::<f32, (), ()>::translation(ox, oy);
    t1.then(&s).then(&t2)
}

/// Hit-test `point` (in the node's parent coordinate space) against `node`.
fn hit_test_node(node: &SvgNode, point: Point2D<f32, ()>) -> Option<usize> {
    if !node.style.is_displayed() {
        return None;
    }
    // `<defs>` and `<symbol>` content is only rendered when referenced via
    // `<use>`, never directly, so it is never a hit target.
    if matches!(
        &node.tag,
        SvgTag::Container(Container::Defs | Container::Symbol)
    ) {
        return None;
    }

    // Node's own transforms: point (parent space) → node local space.
    let local = compute_transform_matrix(&node.transforms)
        .inverse()?
        .transform_point(point);

    // A nested `<svg>` establishes a viewport: subtract its x/y, then apply
    // the inverse of its viewBox → viewport transform.
    let local = match &node.viewport {
        Some(vp) => {
            let p_viewport = Point2D::new(local.x - vp.x.get(), local.y - vp.y.get());
            match &vp.viewport.view_box {
                Some(vb) => {
                    let (sx, sy, ox, oy) = compute_viewbox_transform(
                        vb.width.get(),
                        vb.height.get(),
                        vp.viewport.width.get(),
                        vp.viewport.height.get(),
                        vp.viewport.aspect_ratio.as_ref(),
                    );
                    viewbox_to_viewport(vb, sx, sy, ox, oy)
                        .inverse()?
                        .transform_point(p_viewport)
                },
                None => p_viewport,
            }
        },
        None => local,
    };

    // Children paint on top of the parent's own content, so hit-test them
    // first, in reverse document order (topmost sibling first).
    for child in node.children.iter().rev() {
        if let Some(hit) = hit_test_node(child, local) {
            return Some(hit);
        }
    }

    // The element itself. `visibility: hidden` and `pointer-events: none`
    // disable only this element (descendants were already tested above),
    // matching the renderer's per-element visibility check.
    if !node.style.is_visible() || node.style.pointer_events_none {
        return None;
    }

    // Hit testing follows `pointer-events: visiblePainted` (the SVG default): a
    // shape is a target inside its fill area (when it has a fill) or inside its
    // stroke area (when it has a nonzero-width stroke). A `<line>` has no fill
    // area, so it is only pressable through its stroke.
    //
    // This covers every `Shape` variant, so complex shapes (`polyline`,
    // `polygon`, `path`) are hit-tested identically. The fill rule matters
    // there: an `evenodd` path can have holes that `nonzero` fills.
    match &node.tag {
        SvgTag::Shape(shape) => {
            let Some(bez) = shape.to_bez_path() else {
                return None;
            };
            let point = kurbo::Point::new(local.x as f64, local.y as f64);
            if let Some(fill) = &node.style.fill &&
                fill_contains(&bez, point, fill.fill_rule)
            {
                return node.source_node;
            }
            if stroke_area_contains(node, &bez, point) {
                return node.source_node;
            }
        },
        SvgTag::Text(_) | SvgTag::Image(_) | SvgTag::Container(_) => {},
    }
    None
}

/// Whether `point` lies inside `bez`'s fill area under `rule`.
///
/// kurbo's `contains` uses the non-zero winding rule. `evenodd` differs for
/// self-intersecting outlines and multi-subpath shapes (e.g. a donut whose hole
/// is a second subpath), so the winding parity is evaluated explicitly there.
fn fill_contains(bez: &kurbo::BezPath, point: kurbo::Point, rule: FillRule) -> bool {
    let winding = bez.winding(point);
    match rule {
        FillRule::NonZero => winding != 0,
        FillRule::EvenOdd => winding % 2 != 0,
    }
}

/// Whether `point` lies within the node's stroke area: inside the outline the
/// stroke would paint for `bez` under the node's stroke width, cap, join and
/// miter limit.
///
/// This mirrors `pointer-events: visiblePainted`'s stroke half — matching the
/// painted stroke area means expanding the centerline ([`bez`]) into its stroke
/// outline and testing containment, which also covers round/square line caps.
/// A node with no stroke paint or a zero width has no stroke area.
fn stroke_area_contains(node: &SvgNode, bez: &kurbo::BezPath, point: kurbo::Point) -> bool {
    let Some(stroke) = &node.style.stroke else {
        return false;
    };
    if stroke.paint_server.is_none() {
        return false;
    }
    let width = stroke.width.get();
    if width <= 0.0 {
        return false;
    }
    let kurbo_stroke = kurbo::Stroke::new(width as f64)
        .with_caps(match stroke.line_cap {
            LineCap::Butt => kurbo::Cap::Butt,
            LineCap::Round => kurbo::Cap::Round,
            LineCap::Square => kurbo::Cap::Square,
        })
        .with_join(match stroke.line_join {
            // `miter-clip` and `arcs` have no kurbo equivalent; both behave
            // like a miter for the purposes of the painted area.
            LineJoin::Miter | LineJoin::MiterClip | LineJoin::Arcs => kurbo::Join::Miter,
            LineJoin::Round => kurbo::Join::Round,
            LineJoin::Bevel => kurbo::Join::Bevel,
        })
        .with_miter_limit(f64::from(stroke.miter_limit).max(1.0));
    let outline = kurbo::stroke(bez.iter(), &kurbo_stroke, &kurbo::StrokeOpts::default(), 0.1);
    outline.contains(point)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::element::shape::{
        Circle, Ellipse, Line, Path, Polygon, Polyline, Rectangle, Shape,
    };
    use crate::model::geometry::{PathCommand, PathData, Point};
    use crate::model::style::paint::{FillParams, StrokeParams};
    use crate::model::style::paint_servers::PaintServer;
    use crate::model::style::{FillRule, NodeStyle};
    use crate::model::units::{Length, Opacity};

    /// The `source_node` every test node records, so a hit is easy to assert.
    const HIT: Option<usize> = Some(7);

    fn solid() -> PaintServer {
        PaintServer::Solid(svgtypes::Color::new_rgb(10, 20, 30))
    }

    fn fill_style() -> NodeStyle {
        fill_style_with_rule(FillRule::NonZero)
    }

    fn fill_style_with_rule(rule: FillRule) -> NodeStyle {
        NodeStyle {
            fill: Some(FillParams {
                paint_server: Some(solid()),
                opacity: Opacity::ONE,
                fill_rule: rule,
            }),
            ..Default::default()
        }
    }

    fn stroke_style(width: f32) -> NodeStyle {
        NodeStyle {
            stroke: Some(StrokeParams {
                paint_server: Some(solid()),
                opacity: Opacity::ONE,
                width: Length::new(width),
                line_cap: LineCap::Butt,
                line_join: LineJoin::Miter,
                miter_limit: 4.0,
                dash_array: None,
                dash_offset: 0.0,
            }),
            ..Default::default()
        }
    }

    fn node(shape: Shape, style: NodeStyle) -> SvgNode {
        SvgNode {
            id: None,
            tag: SvgTag::Shape(shape),
            style,
            transforms: vec![],
            viewport: None,
            children: vec![],
            source_node: Some(7),
        }
    }

    fn rect() -> Shape {
        Shape::Rect(Rectangle {
            x: Length::new(0.0),
            y: Length::new(0.0),
            width: Length::new(100.0),
            height: Length::new(100.0),
            rx: None,
            ry: None,
            path_length: None,
        })
    }

    fn hit(node: &SvgNode, x: f32, y: f32) -> Option<usize> {
        hit_test_node(node, Point2D::new(x, y))
    }

    #[test]
    fn filled_rect_hits_inside_and_misses_outside() {
        let n = node(rect(), fill_style());
        assert_eq!(hit(&n, 50.0, 50.0), HIT);
        assert_eq!(hit(&n, 150.0, 50.0), None);
    }

    #[test]
    fn stroke_only_circle_hits_on_the_ring_not_the_center() {
        // Circle centred at (50, 50) with radius 40 and a 10-unit stroke: the
        // painted ring spans radii 35..45.
        let shape = Shape::Circle(Circle {
            cx: Length::new(50.0),
            cy: Length::new(50.0),
            r: Length::new(40.0),
            path_length: None,
        });
        let n = node(shape, stroke_style(10.0));
        assert_eq!(hit(&n, 50.0, 8.0), HIT, "on the ring (45 units above centre)");
        assert_eq!(hit(&n, 50.0, 50.0), None, "centre is not painted");
        assert_eq!(hit(&n, 50.0, 98.0), None, "outside the ring");
    }

    #[test]
    fn stroke_only_ellipse_hits_on_the_outline() {
        let shape = Shape::Ellipse(Ellipse {
            cx: Length::new(50.0),
            cy: Length::new(50.0),
            rx: Some(Length::new(40.0)),
            ry: Some(Length::new(20.0)),
            path_length: None,
        });
        let n = node(shape, stroke_style(4.0));
        assert_eq!(hit(&n, 89.0, 50.0), HIT, "on the right edge of the outline");
        assert_eq!(hit(&n, 50.0, 50.0), None, "centre is not painted");
    }

    #[test]
    fn line_is_pressable_through_its_stroke() {
        let shape = Shape::Line(Line {
            x1: Length::new(0.0),
            y1: Length::new(50.0),
            x2: Length::new(100.0),
            y2: Length::new(50.0),
            path_length: None,
        });
        let n = node(shape, stroke_style(10.0));
        assert_eq!(hit(&n, 50.0, 50.0), HIT, "on the line");
        assert_eq!(hit(&n, 50.0, 60.0), None, "beyond the stroke width");
        assert_eq!(hit(&n, 110.0, 50.0), None, "beyond the butt cap");
    }

    #[test]
    fn zero_width_stroke_is_not_hit() {
        let shape = Shape::Line(Line {
            x1: Length::new(0.0),
            y1: Length::new(50.0),
            x2: Length::new(100.0),
            y2: Length::new(50.0),
            path_length: None,
        });
        let n = node(shape, stroke_style(0.0));
        assert_eq!(hit(&n, 50.0, 50.0), None);
    }

    #[test]
    fn pointer_events_none_is_never_hit() {
        let mut style = fill_style();
        style.pointer_events_none = true;
        let n = node(rect(), style);
        assert_eq!(hit(&n, 50.0, 50.0), None);
    }

    // ---- Complex shapes: polygon / polyline / path ----

    fn triangle() -> Shape {
        Shape::Polygon(Polygon {
            points: vec![
                Point::new(0.0, 0.0),
                Point::new(100.0, 0.0),
                Point::new(50.0, 100.0),
            ],
            path_length: None,
        })
    }

    #[test]
    fn polygon_is_hit_inside_its_fill_area() {
        let n = node(triangle(), fill_style());
        assert_eq!(hit(&n, 50.0, 50.0), HIT, "inside the triangle");
        assert_eq!(hit(&n, 5.0, 90.0), None, "outside the triangle");
    }

    #[test]
    fn polyline_is_hit_through_its_stroke() {
        let shape = Shape::Polyline(Polyline {
            points: vec![
                Point::new(0.0, 50.0),
                Point::new(50.0, 0.0),
                Point::new(100.0, 50.0),
            ],
            path_length: None,
        });
        let n = node(shape, stroke_style(10.0));
        assert_eq!(hit(&n, 25.0, 25.0), HIT, "on the first segment");
        assert_eq!(hit(&n, 50.0, 90.0), None, "away from the outline");
    }

    #[test]
    fn filled_polyline_uses_its_implicitly_closed_area() {
        // An open polyline is filled as if closed (SVG), so the interior of the
        // implied triangle is a hit target.
        let shape = Shape::Polyline(Polyline {
            points: vec![
                Point::new(0.0, 50.0),
                Point::new(50.0, 0.0),
                Point::new(100.0, 50.0),
            ],
            path_length: None,
        });
        let n = node(shape, fill_style());
        assert_eq!(hit(&n, 50.0, 40.0), HIT, "inside the implied closure");
    }

    /// A square with a square hole, both contours wound the same direction:
    /// `nonzero` fills the hole, `evenodd` leaves it empty.
    fn square_with_hole() -> Shape {
        let square = |x0: f32, y0: f32, x1: f32, y1: f32| {
            [
                PathCommand::MoveTo(Point::new(x0, y0)),
                PathCommand::LineTo(Point::new(x1, y0)),
                PathCommand::LineTo(Point::new(x1, y1)),
                PathCommand::LineTo(Point::new(x0, y1)),
                PathCommand::Close,
            ]
        };
        let mut commands = square(0.0, 0.0, 100.0, 100.0).to_vec();
        commands.extend(square(40.0, 40.0, 60.0, 60.0));
        Shape::Path(Path {
            path: PathData { commands },
            path_length: None,
        })
    }

    #[test]
    fn path_hole_depends_on_the_fill_rule() {
        // Between the outer square and the hole: always painted.
        for rule in [FillRule::NonZero, FillRule::EvenOdd] {
            let n = node(square_with_hole(), fill_style_with_rule(rule));
            assert_eq!(hit(&n, 10.0, 50.0), HIT, "ring area is filled ({rule:?})");
        }

        // Inside the hole: `evenodd` leaves it empty, `nonzero` fills it.
        let even_odd = node(square_with_hole(), fill_style_with_rule(FillRule::EvenOdd));
        assert_eq!(hit(&even_odd, 50.0, 50.0), None, "evenodd hole");
        let non_zero = node(square_with_hole(), fill_style_with_rule(FillRule::NonZero));
        assert_eq!(hit(&non_zero, 50.0, 50.0), HIT, "nonzero fills the hole");
    }

    #[test]
    fn open_path_is_hit_through_its_stroke() {
        let shape = Shape::Path(Path {
            path: PathData {
                commands: vec![
                    PathCommand::MoveTo(Point::new(0.0, 50.0)),
                    PathCommand::LineTo(Point::new(100.0, 50.0)),
                ],
            },
            path_length: None,
        });
        let n = node(shape, stroke_style(10.0));
        assert_eq!(hit(&n, 50.0, 50.0), HIT, "on the open path's stroke");
        assert_eq!(hit(&n, 50.0, 90.0), None, "away from the stroke");
    }
}
