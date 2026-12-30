/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG hit testing.

use std::collections::HashMap;
use std::sync::Arc;

use euclid::{Point2D, Transform2D};
use kurbo::Shape as _;
use webrender_api::units::{LayoutPoint, LayoutRect, LayoutSize};

use crate::model::document::{ClipPathDef, SvgTree, ViewBox};
use crate::model::element::image::SvgImage;
use crate::model::element::shape::Shape;
use crate::model::element::text::TextSpan;
use crate::model::element::{Container, SvgNode, SvgTag};
use crate::model::style::paint::{LineCap, LineJoin};
use crate::model::style::{FillRule, PointerEvents};
use crate::render::effects::clip::{clip_def_guard, leaf_clip_geometry};
use crate::render::geometry::{
    ClipGeometry, ClipSpace, basic_shape_clip_geometry, clip_geometry_to_complex_clip,
};
use crate::render::renderer::transform::compute_transform_matrix;
use crate::render::traversal::compute_viewbox_transform;

/// Above this segment count, stroke hit-testing degrades to a bounding-box
/// check instead of running kurbo::stroke on every pointer event.
const MAX_HIT_TEST_STROKE_SEGMENTS: usize = 10_000;

/// Total per-hit-test stroke segment budget across all candidate shapes, so
/// pointer moves cannot repeatedly force unbounded kurbo::stroke work.
const MAX_HIT_TEST_STROKE_SEGMENTS_TOTAL: usize = 32_768;

/// Total per-hit-test fill winding budget across all candidate shapes.
const MAX_HIT_TEST_FILL_SEGMENTS_TOTAL: usize = 32_768;

/// Total per-hit-test clip-path winding budget across all candidate clips.
const MAX_HIT_TEST_CLIP_SEGMENTS_TOTAL: usize = 32_768;

/// Total per-hit-test node visits for local-bounds traversal.
const MAX_HIT_TEST_BOUNDS_NODES_TOTAL: usize = 16_384;

/// Maximum render-tree depth traversed by hit testing and local bounds.
const MAX_HIT_TEST_DEPTH: usize = 512;

/// Per-pointer-event work budget shared across the whole hit-test traversal.
struct HitTestBudget {
    remaining_stroke_segments: usize,
    remaining_fill_segments: usize,
    remaining_clip_segments: usize,
    remaining_bounds_nodes: usize,
}

impl HitTestBudget {
    fn new() -> Self {
        Self {
            remaining_stroke_segments: MAX_HIT_TEST_STROKE_SEGMENTS_TOTAL,
            remaining_fill_segments: MAX_HIT_TEST_FILL_SEGMENTS_TOTAL,
            remaining_clip_segments: MAX_HIT_TEST_CLIP_SEGMENTS_TOTAL,
            remaining_bounds_nodes: MAX_HIT_TEST_BOUNDS_NODES_TOTAL,
        }
    }

    fn spend_bounds_node(&mut self) -> bool {
        if self.remaining_bounds_nodes == 0 {
            return false;
        }
        self.remaining_bounds_nodes -= 1;
        true
    }
}

/// Hit-test `point` (CSS px, relative to the root SVG viewport origin) against `tree`, returning the first hit node's [`SvgNode::source_node`].
pub fn hit_test_svg_tree(tree: &SvgTree, point: LayoutPoint, size: LayoutSize) -> Option<usize> {
    let point = Point2D::new(point.x, point.y);
    let point = apply_root_viewbox_inverse(tree, point, size)?;
    let mut budget = HitTestBudget::new();
    hit_test_node(&tree.root, point, &tree.clip_paths, 0, &mut budget)
}

/// Map `point` from root viewport space back into the root `viewBox` user space.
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
    Some(
        viewbox_to_viewport(vb, sx, sy, ox, oy)
            .inverse()?
            .transform_point(point),
    )
}

/// The `viewBox` → viewport transform used by the renderer: `T(-min) · S(s) · T(o)` maps user space → viewport space.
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
fn hit_test_node(
    node: &SvgNode,
    point: Point2D<f32, ()>,
    clip_paths: &HashMap<String, Arc<ClipPathDef>>,
    depth: usize,
    budget: &mut HitTestBudget,
) -> Option<usize> {
    if depth >= MAX_HIT_TEST_DEPTH || !node.style.is_displayed() {
        return None;
    }
    // `<defs>` and `<symbol>` content is only rendered when referenced via `<use>`, never directly, so it is never a hit target.
    if matches!(
        &node.tag,
        SvgTag::Container(Container::Defs | Container::Symbol)
    ) {
        return None;
    }

    let local = local_point(node, point)?;

    // `clip-path` clips the element *and* its descendants, so a point outside the clip never reaches the content.
    if !clip_allows(node, local, clip_paths, depth, budget) {
        return None;
    }

    // Children paint on top of the parent's own content, so hit-test them first, in reverse document order (topmost sibling first).
    for child in node.children.iter().rev() {
        if let Some(hit) = hit_test_node(child, local, clip_paths, depth + 1, budget) {
            return Some(hit);
        }
    }

    let pointer_events = node.style.pointer_events;
    if pointer_events == PointerEvents::None {
        return None;
    }
    if pointer_events.requires_visibility() && !node.style.is_visible() {
        return None;
    }

    let hit = match &node.tag {
        SvgTag::Shape(shape) => shape_hit(node, shape, local, pointer_events, budget),
        SvgTag::Text(span) => text_hit(node, span, local, pointer_events),
        SvgTag::Image(image) => image_hit(image, local, pointer_events),
        SvgTag::Container(_) => container_hit(node, local, pointer_events, depth, budget),
    };
    if hit { node.source_node } else { None }
}

/// Map `point` from the node's parent space into its own local space (transforms, then a nested `<svg>` viewport when present).
fn local_point(node: &SvgNode, point: Point2D<f32, ()>) -> Option<Point2D<f32, ()>> {
    let local = compute_transform_matrix(&node.transforms)
        .inverse()?
        .transform_point(point);

    // A nested `<svg>` establishes a viewport: subtract its x/y, then apply the inverse of its viewBox → viewport transform.
    Some(match &node.viewport {
        Some(viewport) => {
            let point = Point2D::new(local.x - viewport.x.get(), local.y - viewport.y.get());
            match &viewport.viewport.view_box {
                Some(view_box) => {
                    let (sx, sy, ox, oy) = compute_viewbox_transform(
                        view_box.width.get(),
                        view_box.height.get(),
                        viewport.viewport.width.get(),
                        viewport.viewport.height.get(),
                        viewport.viewport.aspect_ratio.as_ref(),
                    );
                    viewbox_to_viewport(view_box, sx, sy, ox, oy)
                        .inverse()?
                        .transform_point(point)
                },
                None => point,
            }
        },
        None => local,
    })
}

/// Whether a shape is hit at `local` under `pointer_events`.
fn shape_hit(
    node: &SvgNode,
    shape: &Shape,
    local: Point2D<f32, ()>,
    pointer_events: PointerEvents,
    budget: &mut HitTestBudget,
) -> bool {
    let Some(bez) = shape.to_bez_path() else {
        return false;
    };
    let point = kurbo::Point::new(local.x as f64, local.y as f64);

    if pointer_events.forces_bounding_box() {
        return bez.bounding_box().contains(point);
    }

    let fill_rule = node
        .style
        .fill
        .as_ref()
        .map(|fill| fill.fill_rule)
        .unwrap_or(FillRule::NonZero);

    // `visiblePainted` requires an actual fill/stroke paint; the other keywords define the area regardless of the paint value.
    let needs_paint = pointer_events == PointerEvents::VisiblePainted;

    if pointer_events.allows_fill() &&
        (!needs_paint || node.style.fill.is_some()) &&
        fill_area_contains(&bez, point, fill_rule, budget)
    {
        return true;
    }

    pointer_events.allows_stroke() && stroke_area_contains(node, &bez, point, needs_paint, budget)
}

/// Whether a text run is hit at `local` under `pointer_events`.
fn text_hit(
    node: &SvgNode,
    span: &TextSpan,
    local: Point2D<f32, ()>,
    pointer_events: PointerEvents,
) -> bool {
    let Some(bounds) = text_hit_box(span) else {
        return false;
    };
    let point = kurbo::Point::new(local.x as f64, local.y as f64);
    if !bounds.contains(point) {
        return false;
    }

    if pointer_events.forces_bounding_box() {
        return true;
    }

    // `visiblePainted` requires the run to be painted at all (fill or stroke); the `fill`/`stroke`/`painted` keywords define the area regardless.
    if pointer_events == PointerEvents::VisiblePainted {
        return node.style.fill.is_some() ||
            node.style
                .stroke
                .as_ref()
                .is_some_and(|stroke| stroke.paint_server.is_some());
    }

    pointer_events.allows_fill() || pointer_events.allows_stroke()
}

/// Whether an `<image>` is hit at `local` under `pointer_events`.
fn image_hit(image: &SvgImage, local: Point2D<f32, ()>, pointer_events: PointerEvents) -> bool {
    if image.width <= 0.0 || image.height <= 0.0 {
        return false;
    }
    if matches!(
        pointer_events,
        PointerEvents::None | PointerEvents::Stroke | PointerEvents::VisibleStroke
    ) {
        return false;
    }
    let point = kurbo::Point::new(local.x as f64, local.y as f64);
    kurbo::Rect::new(
        image.x as f64,
        image.y as f64,
        (image.x + image.width) as f64,
        (image.y + image.height) as f64,
    )
    .contains(point)
}

/// Whether a container is hit at `local` under `pointer_events`.
fn container_hit(
    node: &SvgNode,
    local: Point2D<f32, ()>,
    pointer_events: PointerEvents,
    depth: usize,
    budget: &mut HitTestBudget,
) -> bool {
    if !pointer_events.forces_bounding_box() {
        return false;
    }
    let point = kurbo::Point::new(local.x as f64, local.y as f64);
    let bounds = local_bounds(node, depth, budget).or_else(|| {
        let viewport = node.viewport.as_ref()?;
        Some(match &viewport.viewport.view_box {
            Some(view_box) => kurbo::Rect::new(
                view_box.min_x.get() as f64,
                view_box.min_y.get() as f64,
                (view_box.min_x.get() + view_box.width.get()) as f64,
                (view_box.min_y.get() + view_box.height.get()) as f64,
            ),
            None => kurbo::Rect::new(
                0.0,
                0.0,
                viewport.viewport.width.get() as f64,
                viewport.viewport.height.get() as f64,
            ),
        })
    });
    bounds.is_some_and(|bounds| bounds.contains(point))
}

/// Whether `point` lies inside `bez`'s fill area under `rule`.
fn fill_contains(bez: &kurbo::BezPath, point: kurbo::Point, rule: FillRule) -> bool {
    let winding = bez.winding(point);
    match rule {
        FillRule::NonZero => winding != 0,
        FillRule::EvenOdd => winding % 2 != 0,
    }
}

/// Bounded fill hit-test: charge path segments to the per-event budget and fall
/// back to a bounding-box test when the budget is exhausted.
fn fill_area_contains(
    bez: &kurbo::BezPath,
    point: kurbo::Point,
    rule: FillRule,
    budget: &mut HitTestBudget,
) -> bool {
    let segment_count = bez.elements().len();
    if segment_count > budget.remaining_fill_segments {
        return bez.bounding_box().contains(point);
    }
    budget.remaining_fill_segments -= segment_count;
    fill_contains(bez, point, rule)
}

/// Whether `point` lies within the node's stroke area: inside the outline the stroke would paint for `bez` under the node's stroke width, cap, join ...
fn stroke_area_contains(
    node: &SvgNode,
    bez: &kurbo::BezPath,
    point: kurbo::Point,
    require_paint: bool,
    budget: &mut HitTestBudget,
) -> bool {
    let (width, line_cap, line_join, miter_limit, dash_array, dash_offset) =
        match &node.style.stroke {
            Some(stroke) => {
                if require_paint && stroke.paint_server.is_none() {
                    return false;
                }
                (
                    stroke.width.get(),
                    stroke.line_cap,
                    stroke.line_join,
                    stroke.miter_limit,
                    stroke.dash_array.as_deref(),
                    stroke.dash_offset,
                )
            },
            None => {
                if require_paint {
                    return false;
                }
                (1.0, LineCap::Butt, LineJoin::Miter, 4.0, None, 0.0)
            },
        };
    if width <= 0.0 {
        return false;
    }

    let segment_count = bez.elements().len();
    if segment_count > MAX_HIT_TEST_STROKE_SEGMENTS ||
        segment_count > budget.remaining_stroke_segments
    {
        let bbox = bez.bounding_box();
        let pad = (width as f64) * 0.5 * f64::from(miter_limit).clamp(1.0, 8.0);
        return point.x >= bbox.x0 - pad &&
            point.x <= bbox.x1 + pad &&
            point.y >= bbox.y0 - pad &&
            point.y <= bbox.y1 + pad;
    }
    budget.remaining_stroke_segments -= segment_count;

    let kurbo_stroke = kurbo::Stroke::new(width as f64)
        .with_caps(match line_cap {
            LineCap::Butt => kurbo::Cap::Butt,
            LineCap::Round => kurbo::Cap::Round,
            LineCap::Square => kurbo::Cap::Square,
        })
        .with_join(match line_join {
            // `miter-clip` and `arcs` have no kurbo equivalent; both behave like a miter for the purposes of the painted area.
            LineJoin::Miter | LineJoin::MiterClip | LineJoin::Arcs => kurbo::Join::Miter,
            LineJoin::Round => kurbo::Join::Round,
            LineJoin::Bevel => kurbo::Join::Bevel,
        })
        .with_miter_limit(f64::from(miter_limit).max(1.0));

    // Dashed strokes are hit only on their painted segments (matches Chrome): expand the centerline with the same dash pattern the renderer uses.
    let kurbo_stroke = match dash_array {
        Some(dashes) if !dashes.is_empty() && dashes.iter().sum::<f32>() > 0.0 => {
            let pattern: Vec<f64> = dashes.iter().map(|d| *d as f64).collect();
            kurbo_stroke.with_dashes(f64::from(dash_offset), &pattern)
        },
        _ => kurbo_stroke,
    };

    let outline = kurbo::stroke(
        bez.iter(),
        &kurbo_stroke,
        &kurbo::StrokeOpts::default(),
        0.1,
    );
    outline.contains(point)
}

/// The local-space bounding box of a node's painted content (its own paint plus children), used for `all`/`bounding-box`/`visible` hit areas and for ...
fn local_bounds(node: &SvgNode, depth: usize, budget: &mut HitTestBudget) -> Option<kurbo::Rect> {
    if depth >= MAX_HIT_TEST_DEPTH || !budget.spend_bounds_node() {
        return None;
    }
    let mut bounds: Option<kurbo::Rect> = match &node.tag {
        SvgTag::Shape(shape) => shape.to_bez_path().map(|bez| bez.bounding_box()),
        SvgTag::Text(span) => text_hit_box(span),
        SvgTag::Image(image) => (image.width > 0.0 && image.height > 0.0).then(|| {
            kurbo::Rect::new(
                image.x as f64,
                image.y as f64,
                (image.x + image.width) as f64,
                (image.y + image.height) as f64,
            )
        }),
        SvgTag::Container(_) => None,
    };
    for child in &node.children {
        if let Some(child_bounds) = child_bounds_in_parent(child, depth + 1, budget) {
            bounds = Some(match bounds {
                Some(bounds) => bounds.union(child_bounds),
                None => child_bounds,
            });
        }
    }
    bounds
}

/// A child's `local_bounds` mapped into its parent's coordinate space (nested-viewport mapping first, then the child's transforms).
fn child_bounds_in_parent(
    child: &SvgNode,
    depth: usize,
    budget: &mut HitTestBudget,
) -> Option<kurbo::Rect> {
    let mut bounds = local_bounds(child, depth, budget)?;
    if let Some(viewport) = &child.viewport {
        if let Some(view_box) = &viewport.viewport.view_box {
            let (sx, sy, ox, oy) = compute_viewbox_transform(
                view_box.width.get(),
                view_box.height.get(),
                viewport.viewport.width.get(),
                viewport.viewport.height.get(),
                viewport.viewport.aspect_ratio.as_ref(),
            );
            bounds = transform_rect(bounds, &viewbox_to_viewport(view_box, sx, sy, ox, oy));
        }
        bounds = kurbo::Rect::new(
            bounds.x0 + viewport.x.get() as f64,
            bounds.y0 + viewport.y.get() as f64,
            bounds.x1 + viewport.x.get() as f64,
            bounds.y1 + viewport.y.get() as f64,
        );
    }
    Some(transform_rect(
        bounds,
        &compute_transform_matrix(&child.transforms),
    ))
}

/// The axis-aligned bounding box of `rect` after applying the affine `transform`.
fn transform_rect(rect: kurbo::Rect, transform: &Transform2D<f32, (), ()>) -> kurbo::Rect {
    let corners = [
        (rect.x0 as f32, rect.y0 as f32),
        (rect.x1 as f32, rect.y0 as f32),
        (rect.x1 as f32, rect.y1 as f32),
        (rect.x0 as f32, rect.y1 as f32),
    ];
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (x, y) in corners {
        let point = transform.transform_point(Point2D::new(x, y));
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    kurbo::Rect::new(min_x as f64, min_y as f64, max_x as f64, max_y as f64)
}

/// The hit area of a text run: the union of its per-glyph advance boxes (glyph x/advance × the font's ascent/descent around the baseline).
fn text_hit_box(span: &TextSpan) -> Option<kurbo::Rect> {
    let font_size = if span.font_size > 0.0 {
        span.font_size
    } else {
        16.0
    };
    let alignment = span.text_anchor.alignment_offset();
    let anchor_offset = (if span.rtl {
        -1.0 - alignment
    } else {
        alignment
    }) * span.total_advance();
    let base_x = span.origin_x() + span.advance_offset + anchor_offset;
    let base_y = span.origin_y();
    // Ascent/descent approximation: 0.85em above and 0.15em below the baseline (matches the browser's default text box height for common fonts).
    let ascent = font_size * 0.85;
    let descent = font_size * 0.15;

    if span.glyphs.is_empty() {
        let width = span.total_advance();
        if width <= 0.0 {
            return None;
        }
        return Some(kurbo::Rect::new(
            (base_x + 0.0) as f64,
            (base_y - ascent) as f64,
            (base_x + width) as f64,
            (base_y + descent) as f64,
        ));
    }

    let mut bounds: Option<kurbo::Rect> = None;
    for glyph in &span.glyphs {
        let x0 = (base_x + glyph.x) as f64;
        let x1 = (base_x + glyph.x + glyph.advance) as f64;
        let y0 = (base_y + glyph.y - ascent) as f64;
        let y1 = (base_y + glyph.y + descent) as f64;
        let glyph_box = kurbo::Rect::new(x0, y0, x1.max(x0), y1);
        bounds = Some(match bounds {
            Some(bounds) => bounds.union(glyph_box),
            None => glyph_box,
        });
    }
    bounds
}

/// Whether `local` survives the node's `clip-path` (URL reference or CSS basic shape).
fn clip_allows(
    node: &SvgNode,
    local: Point2D<f32, ()>,
    clip_paths: &HashMap<String, Arc<ClipPathDef>>,
    depth: usize,
    budget: &mut HitTestBudget,
) -> bool {
    let point = kurbo::Point::new(local.x as f64, local.y as f64);

    if let Some(clip_def) = node
        .style
        .clip_path
        .as_ref()
        .and_then(|clip_path| clip_path.resolve(clip_paths))
    {
        let bbox = local_bounds(node, depth, budget).map(to_layout_rect);
        if !clip_def_contains(
            clip_def,
            point,
            bbox,
            clip_paths,
            &mut Vec::new(),
            0,
            budget,
        ) {
            return false;
        }
    }

    if let Some(basic_shape) = &node.style.basic_shape_clip {
        let bbox = local_bounds(node, depth, budget).map(to_layout_rect);
        let Some(geometry) =
            basic_shape_clip_geometry(basic_shape, LayoutPoint::new(0.0, 0.0), bbox)
        else {
            return false;
        };
        if !geometry_contains(&geometry, point, budget) {
            return false;
        }
    }

    true
}

/// Whether `point` lies inside the clip region defined by `clip_def`.
fn clip_def_contains(
    clip_def: &ClipPathDef,
    point: kurbo::Point,
    bbox: Option<LayoutRect>,
    clip_paths: &HashMap<String, Arc<ClipPathDef>>,
    visited: &mut Vec<usize>,
    depth: usize,
    budget: &mut HitTestBudget,
) -> bool {
    let key = clip_def as *const ClipPathDef as usize;
    if clip_def_guard(key, visited, depth) {
        // Intentional fail-open shared with render-side clip resolution.
        return true;
    }
    visited.push(key);
    if let Some(nested) = clip_def
        .clip_path
        .as_ref()
        .and_then(|clip_path| clip_path.resolve(clip_paths)) &&
        !clip_def_contains(nested, point, bbox, clip_paths, visited, depth + 1, budget)
    {
        visited.pop();
        return false;
    }

    let space = ClipSpace::new(LayoutPoint::new(0.0, 0.0), clip_def.clip_path_units, bbox);
    let mut has_geometry = false;
    let mut hit = false;
    clip_def.root.for_each_effect_leaf(&mut |leaf, style| {
        // `clip-rule` is inherited: the `<clipPath>` element's rule is the default, and a leaf's own `evenodd` overrides it.
        let rule = if style.clip_rule == FillRule::EvenOdd {
            FillRule::EvenOdd
        } else {
            clip_def.clip_rule
        };
        let estimate = clip_leaf_segment_estimate(leaf);
        if estimate > budget.remaining_clip_segments {
            budget.remaining_clip_segments = 0;
            // Fail open once the clip-work budget is exhausted, matching the shared clip guard policy.
            has_geometry = true;
            hit = true;
            return;
        }
        budget.remaining_clip_segments -= estimate;
        if let Some(geometry) = leaf_clip_geometry(leaf, space, rule) {
            has_geometry = true;
            if geometry_contains_unbudgeted(&geometry, point) {
                hit = true;
            }
        }
    });

    visited.pop();
    has_geometry && hit
}

/// Conservative segment estimate for a clip leaf before building its geometry.
fn clip_leaf_segment_estimate(leaf: crate::render::EffectLeaf<'_>) -> usize {
    use crate::model::element::shape::Shape;
    use crate::render::EffectLeaf;
    match leaf {
        EffectLeaf::Shape(Shape::Path(path)) => path.path.commands.len().max(1),
        EffectLeaf::Shape(Shape::Polygon(polygon)) => polygon.points.len().saturating_add(1).max(1),
        EffectLeaf::Shape(Shape::Polyline(polyline)) => polyline.points.len().max(1),
        EffectLeaf::Shape(_) => 16,
        EffectLeaf::Text(span) => span.glyphs.len().saturating_mul(8).max(1),
        EffectLeaf::Image(_) => 4,
    }
}

fn clip_geometry_segment_count(geometry: &ClipGeometry) -> usize {
    match geometry {
        ClipGeometry::Path { path, .. } => path.elements().len().max(1),
        ClipGeometry::Rect { .. } => 4,
        ClipGeometry::RoundedRect { .. } => 16,
    }
}

fn clip_geometry_bounds_contains(geometry: &ClipGeometry, point: kurbo::Point) -> bool {
    let bounds = match geometry {
        ClipGeometry::RoundedRect { bounds, .. } |
        ClipGeometry::Rect { bounds } |
        ClipGeometry::Path { bounds, .. } => bounds,
    };
    let b = kurbo::Rect::new(
        bounds.min.x as f64,
        bounds.min.y as f64,
        bounds.max.x as f64,
        bounds.max.y as f64,
    );
    b.contains(point)
}

fn geometry_contains_unbudgeted(geometry: &ClipGeometry, point: kurbo::Point) -> bool {
    let Some(clip) = clip_geometry_to_complex_clip(geometry) else {
        return false;
    };
    fill_contains(&clip.path, point, clip.fill_rule)
}

/// Whether `point` is inside a resolved [`ClipGeometry`], bounded by the hit-test clip budget.
fn geometry_contains(
    geometry: &ClipGeometry,
    point: kurbo::Point,
    budget: &mut HitTestBudget,
) -> bool {
    let segments = clip_geometry_segment_count(geometry);
    if segments > budget.remaining_clip_segments {
        budget.remaining_clip_segments = 0;
        return clip_geometry_bounds_contains(geometry, point);
    }
    budget.remaining_clip_segments -= segments;
    geometry_contains_unbudgeted(geometry, point)
}

fn to_layout_rect(rect: kurbo::Rect) -> LayoutRect {
    LayoutRect::new(
        LayoutPoint::new(rect.x0 as f32, rect.y0 as f32),
        LayoutPoint::new(rect.x1 as f32, rect.y1 as f32),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::model::document::{ClipPathUnits, DefRef};
    use crate::model::element::shape::{
        Circle, Ellipse, Line, Path, Polygon, Polyline, Rectangle, Shape,
    };
    use crate::model::geometry::{PathCommand, PathData, Point};
    use crate::model::style::NodeStyle;
    use crate::model::style::paint::{FillParams, StrokeParams};
    use crate::model::style::paint_servers::PaintServer;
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

    fn shape_node(shape: Shape, style: NodeStyle) -> SvgNode {
        node_with(SvgTag::Shape(shape), style)
    }

    fn node_with(tag: SvgTag, style: NodeStyle) -> SvgNode {
        SvgNode {
            id: None,
            tag,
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
        let clip_paths = HashMap::new();
        let mut budget = HitTestBudget::new();
        hit_test_node(node, Point2D::new(x, y), &clip_paths, 0, &mut budget)
    }

    #[test]
    fn filled_rect_hits_inside_and_misses_outside() {
        let n = shape_node(rect(), fill_style());
        assert_eq!(hit(&n, 50.0, 50.0), HIT);
        assert_eq!(hit(&n, 150.0, 50.0), None);
    }

    #[test]
    fn stroke_only_circle_hits_on_the_ring_not_the_center() {
        // Circle centred at (50, 50) with radius 40 and a 10-unit stroke: the painted ring spans radii 35..45.
        let shape = Shape::Circle(Circle {
            cx: Length::new(50.0),
            cy: Length::new(50.0),
            r: Length::new(40.0),
            path_length: None,
        });
        let n = shape_node(shape, stroke_style(10.0));
        assert_eq!(
            hit(&n, 50.0, 8.0),
            HIT,
            "on the ring (45 units above centre)"
        );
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
        let n = shape_node(shape, stroke_style(4.0));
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
        let n = shape_node(shape, stroke_style(10.0));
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
        let n = shape_node(shape, stroke_style(0.0));
        assert_eq!(hit(&n, 50.0, 50.0), None);
    }

    #[test]
    fn pointer_events_none_is_never_hit() {
        let mut style = fill_style();
        style.pointer_events = PointerEvents::None;
        let n = shape_node(rect(), style);
        assert_eq!(hit(&n, 50.0, 50.0), None);
    }

    #[test]
    fn pointer_events_fill_hits_only_the_fill_area() {
        let mut style = stroke_style(20.0);
        style.fill = fill_style().fill;
        style.pointer_events = PointerEvents::Fill;
        let n = shape_node(rect(), style);
        assert_eq!(hit(&n, 50.0, 50.0), HIT, "interior");
        assert_eq!(
            hit(&n, 50.0, -5.0),
            None,
            "stroke-only area is not a target"
        );
    }

    #[test]
    fn pointer_events_stroke_hits_only_the_stroke_area() {
        let mut style = stroke_style(10.0);
        style.fill = None;
        style.pointer_events = PointerEvents::Stroke;
        let shape = Shape::Circle(Circle {
            cx: Length::new(50.0),
            cy: Length::new(50.0),
            r: Length::new(40.0),
            path_length: None,
        });
        let n = shape_node(shape, style);
        assert_eq!(hit(&n, 50.0, 8.0), HIT, "on the ring");
        assert_eq!(hit(&n, 50.0, 50.0), None, "centre");
    }

    #[test]
    fn pointer_events_all_and_bounding_box_hit_the_whole_box() {
        for mode in [PointerEvents::All, PointerEvents::BoundingBox] {
            let mut style = NodeStyle::default();
            style.pointer_events = mode;
            let n = shape_node(rect(), style);
            assert_eq!(hit(&n, 50.0, 50.0), HIT, "interior, no paint ({mode:?})");
            assert_eq!(hit(&n, 150.0, 50.0), None, "outside the box ({mode:?})");
        }
    }

    #[test]
    fn pointers_events_all_on_a_group_hits_its_bounds() {
        let mut style = NodeStyle::default();
        style.pointer_events = PointerEvents::All;
        let mut group = node_with(SvgTag::Container(Container::Group), style);
        group.children = vec![Arc::new(shape_node(rect(), fill_style()))];
        assert_eq!(hit(&group, 50.0, 50.0), HIT);
        assert_eq!(hit(&group, 150.0, 50.0), None);
    }

    #[test]
    fn dashed_stroke_gap_is_not_hit() {
        let mut style = stroke_style(10.0);
        if let Some(stroke) = &mut style.stroke {
            stroke.dash_array = Some(vec![20.0, 20.0]);
        }
        let shape = Shape::Line(Line {
            x1: Length::new(0.0),
            y1: Length::new(50.0),
            x2: Length::new(100.0),
            y2: Length::new(50.0),
            path_length: None,
        });
        let n = shape_node(shape, style);
        assert_eq!(hit(&n, 10.0, 50.0), HIT, "on the first dash");
        assert_eq!(hit(&n, 30.0, 50.0), None, "in the first gap");
        assert_eq!(hit(&n, 50.0, 50.0), HIT, "on the second dash");
    }

    #[test]
    fn image_is_hit_inside_its_rectangle() {
        let image = SvgImage {
            x: 10.0,
            y: 20.0,
            width: 100.0,
            height: 50.0,
            href: None,
            image_key: None,
            natural_width: None,
            natural_height: None,
            preserve_aspect_ratio: Default::default(),
            broken_image: false,
        };
        let n = node_with(SvgTag::Image(image), NodeStyle::default());
        assert_eq!(hit(&n, 60.0, 45.0), HIT);
        assert_eq!(hit(&n, 5.0, 45.0), None);
        assert_eq!(hit(&n, 60.0, 80.0), None);
    }

    #[test]
    fn clip_path_clips_hit_testing() {
        let clip_rect = shape_node(rect(), fill_style());
        let clip_def = ClipPathDef {
            root: SvgNode {
                id: None,
                tag: SvgTag::Container(Container::Group),
                style: NodeStyle::default(),
                transforms: vec![],
                viewport: None,
                children: vec![Arc::new(SvgNode {
                    tag: SvgTag::Shape(Shape::Rect(Rectangle {
                        x: Length::new(0.0),
                        y: Length::new(0.0),
                        width: Length::new(50.0),
                        height: Length::new(100.0),
                        rx: None,
                        ry: None,
                        path_length: None,
                    })),
                    source_node: None,
                    ..clip_rect
                })],
                source_node: None,
            },
            clip_path_units: ClipPathUnits::UserSpaceOnUse,
            clip_path: None,
            clip_rule: FillRule::NonZero,
        };
        let mut style = fill_style();
        style.clip_path = Some(DefRef::Resolved(Arc::new(clip_def)));
        let n = shape_node(rect(), style);
        assert_eq!(hit(&n, 25.0, 50.0), HIT, "inside the clip");
        assert_eq!(hit(&n, 75.0, 50.0), None, "clipped away");
    }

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
        let n = shape_node(triangle(), fill_style());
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
        let n = shape_node(shape, stroke_style(10.0));
        assert_eq!(hit(&n, 25.0, 25.0), HIT, "on the first segment");
        assert_eq!(hit(&n, 50.0, 90.0), None, "away from the outline");
    }

    #[test]
    fn filled_polyline_uses_its_implicitly_closed_area() {
        // An open polyline is filled as if closed (SVG), so the interior of the implied triangle is a hit target.
        let shape = Shape::Polyline(Polyline {
            points: vec![
                Point::new(0.0, 50.0),
                Point::new(50.0, 0.0),
                Point::new(100.0, 50.0),
            ],
            path_length: None,
        });
        let n = shape_node(shape, fill_style());
        assert_eq!(hit(&n, 50.0, 40.0), HIT, "inside the implied closure");
    }

    /// A square with a square hole, both contours wound the same direction: `nonzero` fills the hole, `evenodd` leaves it empty.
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
        for rule in [FillRule::NonZero, FillRule::EvenOdd] {
            let n = shape_node(square_with_hole(), fill_style_with_rule(rule));
            assert_eq!(hit(&n, 10.0, 50.0), HIT, "ring area is filled ({rule:?})");
        }

        let even_odd = shape_node(square_with_hole(), fill_style_with_rule(FillRule::EvenOdd));
        assert_eq!(hit(&even_odd, 50.0, 50.0), None, "evenodd hole");
        let non_zero = shape_node(square_with_hole(), fill_style_with_rule(FillRule::NonZero));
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
        let n = shape_node(shape, stroke_style(10.0));
        assert_eq!(hit(&n, 50.0, 50.0), HIT, "on the open path's stroke");
        assert_eq!(hit(&n, 50.0, 90.0), None, "away from the stroke");
    }
}
