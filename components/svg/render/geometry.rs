/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Render-space geometry: clip geometry resolution and shape → bez-path conversion used by the WebRender / vello_cpu pipeline.

use kurbo::Shape as _;
use webrender_api::BorderRadius;
use webrender_api::units::{LayoutPoint, LayoutRect, LayoutSize};

use crate::model::document::ClipPathUnits;
use crate::model::element::shape::{Circle, Ellipse, Path, Polygon, Polyline, Rectangle, Shape};
use crate::model::element::text::TextSpan;
use crate::model::geometry::{PathCommand, PathData, Point};
use crate::model::style::{BasicShapeClip, FillRule, ShapeRadius};
use crate::model::units::LengthOrPercent;

/// How clip/mask geometry maps from its local coordinates into the clipped element's coordinate space.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClipSpace {
    pub sx: f32,
    pub sy: f32,
    pub ox: f32,
    pub oy: f32,
}

impl ClipSpace {
    /// Resolve the clip coordinate transform.
    pub(crate) fn new(
        svg_origin: LayoutPoint,
        units: ClipPathUnits,
        bbox: Option<LayoutRect>,
    ) -> Self {
        if units == ClipPathUnits::ObjectBoundingBox {
            if let Some(b) = bbox {
                if b.size().width > 0.0 && b.size().height > 0.0 {
                    return Self {
                        sx: b.size().width,
                        sy: b.size().height,
                        ox: svg_origin.x + b.min.x,
                        oy: svg_origin.y + b.min.y,
                    };
                }
            }
        }
        Self {
            sx: 1.0,
            sy: 1.0,
            ox: svg_origin.x,
            oy: svg_origin.y,
        }
    }

    /// The uniform scale for a length that cannot be resolved per-axis — the radius of a `<circle>` under `objectBoundingBox`, per the SVG 1.1 note ...
    pub(crate) fn uniform_scale(self) -> f32 {
        ((self.sx * self.sx + self.sy * self.sy) / 2.0).sqrt()
    }
}

/// Clip geometry result — the resolved shape a clip-path/mask applies.
#[derive(Debug, Clone)]
pub(crate) enum ClipGeometry {
    RoundedRect {
        bounds: LayoutRect,
        radii: BorderRadius,
    },
    Rect {
        bounds: LayoutRect,
    },
    Path {
        bounds: LayoutRect,
        path: kurbo::BezPath,
        fill_rule: FillRule,
    },
}

/// A clip that must be applied during vello_cpu rasterization.
#[derive(Debug, Clone)]
pub(crate) struct ComplexClip {
    /// The clip path in target user space (already translated by the node's `cur_origin`/`svg_origin`).
    pub path: kurbo::BezPath,
    pub fill_rule: FillRule,
    /// True when this clip also has an exact WebRender clip-chain equivalent (circle/rect/rounded-rect), so native shapes can keep using the chain instead ...
    pub native: bool,
}

/// Convert resolved clip geometry into a [`ComplexClip`] for CPU-rasterized shapes.
pub(crate) fn clip_geometry_to_complex_clip(geometry: &ClipGeometry) -> Option<ComplexClip> {
    use kurbo::{Ellipse, Rect, RoundedRect, Vec2};

    let (path, native) = match geometry {
        ClipGeometry::RoundedRect { bounds, radii } => {
            // This codebase builds rounded-rect radii with `all_equal_radius`, so all four corners share one (rx, ry).
            let rx = radii.top_left.width as f64;
            let ry = radii.top_left.height as f64;
            let w = bounds.size().width as f64;
            let h = bounds.size().height as f64;
            if (rx - w / 2.0).abs() < 0.001 && (ry - h / 2.0).abs() < 0.001 {
                (
                    Ellipse::new(
                        (bounds.min.x as f64 + w / 2.0, bounds.min.y as f64 + h / 2.0),
                        Vec2::new(rx, ry),
                        0.0,
                    )
                    .to_path(0.1),
                    true,
                )
            } else {
                // Circular-corner rounded rect (or a circular approximation for the rare elliptical-corner case, which kurbo can't express).
                let r = if (rx - ry).abs() < 0.001 {
                    rx
                } else {
                    (rx + ry) / 2.0
                };
                (
                    RoundedRect::new(
                        bounds.min.x as f64,
                        bounds.min.y as f64,
                        bounds.max.x as f64,
                        bounds.max.y as f64,
                        r,
                    )
                    .to_path(0.1),
                    true,
                )
            }
        },
        ClipGeometry::Rect { bounds } => (
            Rect::new(
                bounds.min.x as f64,
                bounds.min.y as f64,
                bounds.max.x as f64,
                bounds.max.y as f64,
            )
            .to_path(0.1),
            true,
        ),
        ClipGeometry::Path {
            path, fill_rule, ..
        } => {
            return Some(ComplexClip {
                path: path.clone(),
                fill_rule: *fill_rule,
                native: false,
            });
        },
    };

    Some(ComplexClip {
        path,
        fill_rule: FillRule::NonZero,
        native,
    })
}

impl Shape {
    /// Return clip geometry for this shape, if supported.
    pub(crate) fn clip_info(&self, space: ClipSpace, clip_rule: FillRule) -> Option<ClipGeometry> {
        match self {
            Shape::Rect(r) => r.clip_info(space),
            Shape::Circle(c) => c.clip_info(space),
            Shape::Ellipse(e) => e.clip_info(space),
            Shape::Polygon(p) => p.clip_info(space, clip_rule),
            Shape::Polyline(p) => p.clip_info(space, clip_rule),
            Shape::Path(p) => p.clip_info(space, clip_rule),
            Shape::Line(_) => None,
        }
    }

    /// Axis-aligned bounding box of the shape's fill geometry in local coordinates (no stroke expansion), used to resolve the SVG filter region ...
    pub(crate) fn local_bounds(&self) -> LayoutRect {
        let Some(bez) = self.to_bez_path() else {
            return LayoutRect::zero();
        };
        let b = bez.bounding_box();
        LayoutRect::from_origin_and_size(
            LayoutPoint::new(b.x0 as f32, b.y0 as f32),
            LayoutSize::new((b.x1 - b.x0) as f32, (b.y1 - b.y0) as f32),
        )
    }

    /// Convert the shape to a [`kurbo::BezPath`] in its local coordinate space, used for vello_cpu rasterization (gradient fills/strokes).
    pub(crate) fn to_bez_path(&self) -> Option<kurbo::BezPath> {
        use kurbo::{BezPath, Circle, Ellipse, Rect, RoundedRect, RoundedRectRadii, Vec2};

        match self {
            Shape::Rect(r) => {
                let x0 = r.x.get() as f64;
                let y0 = r.y.get() as f64;
                let x1 = (r.x.get() + r.width.get()) as f64;
                let y1 = (r.y.get() + r.height.get()) as f64;
                let (rx_len, ry_len) = r.resolved_radii();
                let rx = rx_len.get() as f64;
                let ry = ry_len.get() as f64;
                if rx > 0.0 || ry > 0.0 {
                    let radius = (rx + ry) / 2.0;
                    Some(
                        RoundedRect::new(x0, y0, x1, y1, RoundedRectRadii::from(radius))
                            .to_path(0.1),
                    )
                } else {
                    Some(Rect::new(x0, y0, x1, y1).to_path(0.1))
                }
            },
            Shape::Circle(c) => Some(
                Circle::new((c.cx.get() as f64, c.cy.get() as f64), c.r.get() as f64).to_path(0.1),
            ),
            Shape::Ellipse(e) => {
                let (rx, ry) = e.resolved_radii()?;
                if rx.get() <= 0.0 || ry.get() <= 0.0 {
                    return None;
                }
                Some(
                    Ellipse::new(
                        (e.cx.get() as f64, e.cy.get() as f64),
                        Vec2::new(rx.get() as f64, ry.get() as f64),
                        0.0,
                    )
                    .to_path(0.1),
                )
            },
            Shape::Line(l) => {
                let mut bez = BezPath::new();
                bez.move_to((l.x1.get() as f64, l.y1.get() as f64));
                bez.line_to((l.x2.get() as f64, l.y2.get() as f64));
                Some(bez)
            },
            Shape::Polyline(p) => (p.points.len() >= 2).then(|| points_to_bez(&p.points, false)),
            Shape::Polygon(p) => {
                (p.points.len() >= 2).then(|| points_to_bez(&p.points, p.points.len() > 2))
            },
            Shape::Path(p) => Some(path_data_to_bez(&p.path)),
        }
    }
}

impl Circle {
    /// Clip geometry for this circle.
    pub(crate) fn clip_info(&self, space: ClipSpace) -> Option<ClipGeometry> {
        let cx = self.cx.get() * space.sx + space.ox;
        let cy = self.cy.get() * space.sy + space.oy;
        // A `<circle>` in `objectBoundingBox` units is scaled per axis by the clipped element's bbox, so it becomes an ellipse unless the box is square ...
        let rx = self.r.get() * space.sx;
        let ry = self.r.get() * space.sy;
        let bounds = LayoutRect::from_origin_and_size(
            LayoutPoint::new(cx - rx, cy - ry),
            LayoutSize::new(rx * 2.0, ry * 2.0),
        );
        Some(ClipGeometry::RoundedRect {
            bounds,
            radii: all_equal_radius(rx, ry),
        })
    }
}

impl Rectangle {
    /// Clip geometry for this rectangle.
    pub(crate) fn clip_info(&self, space: ClipSpace) -> Option<ClipGeometry> {
        let x = self.x.get() * space.sx + space.ox;
        let y = self.y.get() * space.sy + space.oy;
        let w = self.width.get() * space.sx;
        let h = self.height.get() * space.sy;
        let bounds =
            LayoutRect::from_origin_and_size(LayoutPoint::new(x, y), LayoutSize::new(w, h));
        let radii = match (self.rx, self.ry) {
            (Some(rx), _) if rx.get() > 0.0 => {
                let ry = self.ry.unwrap_or(rx);
                Some(all_equal_radius(
                    (rx.get() * space.sx).clamp(0.0, w / 2.0),
                    (ry.get() * space.sy).clamp(0.0, h / 2.0),
                ))
            },
            (_, Some(ry)) if ry.get() > 0.0 => Some(all_equal_radius(
                (ry.get() * space.sy).clamp(0.0, h / 2.0),
                (ry.get() * space.sy).clamp(0.0, h / 2.0),
            )),
            _ => None,
        };
        Some(match radii {
            Some(r) => ClipGeometry::RoundedRect { bounds, radii: r },
            None => ClipGeometry::Rect { bounds },
        })
    }
}

impl Ellipse {
    /// Clip geometry for this ellipse.
    pub(crate) fn clip_info(&self, space: ClipSpace) -> Option<ClipGeometry> {
        let (rx_len, ry_len) = self.resolved_radii()?;
        let cx = self.cx.get() * space.sx + space.ox;
        let cy = self.cy.get() * space.sy + space.oy;
        let rx = rx_len.get() * space.sx;
        let ry = ry_len.get() * space.sy;
        let bounds = LayoutRect::from_origin_and_size(
            LayoutPoint::new(cx - rx, cy - ry),
            LayoutSize::new(rx * 2.0, ry * 2.0),
        );
        Some(ClipGeometry::RoundedRect {
            bounds,
            radii: all_equal_radius(rx, ry),
        })
    }
}

impl Polygon {
    /// Clip geometry for this polygon (closed fill path around all points).
    pub(crate) fn clip_info(&self, space: ClipSpace, clip_rule: FillRule) -> Option<ClipGeometry> {
        if self.points.len() < 3 {
            return None;
        }
        Some(clip_path_geometry(
            &points_to_bez(&self.points, true),
            space,
            clip_rule,
        ))
    }
}

impl Polyline {
    /// Clip geometry for this polyline.
    pub(crate) fn clip_info(&self, space: ClipSpace, clip_rule: FillRule) -> Option<ClipGeometry> {
        if self.points.len() < 3 {
            return None;
        }
        Some(clip_path_geometry(
            &points_to_bez(&self.points, true),
            space,
            clip_rule,
        ))
    }
}

impl Path {
    /// Clip geometry for this path (the exact path outline, curves preserved).
    pub(crate) fn clip_info(&self, space: ClipSpace, clip_rule: FillRule) -> Option<ClipGeometry> {
        if self.path.commands.is_empty() {
            return None;
        }
        Some(clip_path_geometry(
            &path_data_to_bez(&self.path),
            space,
            clip_rule,
        ))
    }
}

/// Build an open or closed [`kurbo::BezPath`] from a list of model [`Point`]s.
pub(crate) fn points_to_bez(points: &[Point], close: bool) -> kurbo::BezPath {
    let mut bez = kurbo::BezPath::new();
    for (i, p) in points.iter().enumerate() {
        if i == 0 {
            bez.move_to((p.x as f64, p.y as f64));
        } else {
            bez.line_to((p.x as f64, p.y as f64));
        }
    }
    // Closing an empty path (no preceding `MoveTo`) panics in kurbo.
    if close && !points.is_empty() {
        bez.close_path();
    }
    bez
}

/// Build a combined fill path for a text span from its shaped glyph outlines, in the span's local user space.
pub(crate) fn text_to_bez_path(span: &TextSpan) -> Option<kurbo::BezPath> {
    let offset = span.text_anchor.alignment_offset();
    let anchor_offset = (if span.rtl { -1.0 - offset } else { offset }) * span.total_advance();
    let base_x = span.origin_x() + span.advance_offset + anchor_offset;
    let base_y = span.origin_y();

    let mut path = kurbo::BezPath::new();
    let mut any = false;
    for g in &span.glyphs {
        let Some(outline) = g.outline.as_ref() else {
            continue;
        };
        for contour in outline {
            if contour.len() < 2 {
                continue;
            }
            for (i, &(cx, cy)) in contour.iter().enumerate() {
                let x = (base_x + g.x + cx) as f64;
                let y = (base_y + g.y + cy) as f64;
                if i == 0 {
                    path.move_to((x, y));
                } else {
                    path.line_to((x, y));
                }
            }
            path.close_path();
            any = true;
        }
    }
    any.then_some(path)
}

/// Convert a model [`PathData`] back into a [`kurbo::BezPath`] for rasterization.
pub(crate) fn path_data_to_bez(path: &PathData) -> kurbo::BezPath {
    let mut bez = kurbo::BezPath::new();
    for cmd in &path.commands {
        match cmd {
            PathCommand::MoveTo(p) => bez.move_to((p.x as f64, p.y as f64)),
            PathCommand::LineTo(p) => bez.line_to((p.x as f64, p.y as f64)),
            PathCommand::QuadTo(c, p) => {
                bez.quad_to((c.x as f64, c.y as f64), (p.x as f64, p.y as f64))
            },
            PathCommand::CurveTo(c1, c2, p) => bez.curve_to(
                (c1.x as f64, c1.y as f64),
                (c2.x as f64, c2.y as f64),
                (p.x as f64, p.y as f64),
            ),
            PathCommand::Close => bez.close_path(),
        }
    }
    bez
}

/// Translate a local-space [`kurbo::BezPath`] into clip space via [`ClipSpace`]: per-axis scale (objectBoundingBox fractions, or identity) then ...
pub(crate) fn transform_clip_path(path: &kurbo::BezPath, space: ClipSpace) -> kurbo::BezPath {
    let mut transformed = path.clone();
    transformed.apply_affine(kurbo::Affine::scale_non_uniform(
        space.sx as f64,
        space.sy as f64,
    ));
    transformed.apply_affine(kurbo::Affine::translate((space.ox as f64, space.oy as f64)));
    transformed
}

/// Build a [`ClipGeometry::Path`] from a local-space [`kurbo::BezPath`]: transform it into clip space, derive its bounding box, and tag it with the ...
pub(crate) fn clip_path_geometry(
    path: &kurbo::BezPath,
    space: ClipSpace,
    fill_rule: FillRule,
) -> ClipGeometry {
    let transformed = transform_clip_path(path, space);
    let bbox = transformed.bounding_box();
    let bounds = LayoutRect::from_origin_and_size(
        LayoutPoint::new(bbox.x0 as f32, bbox.y0 as f32),
        LayoutSize::new(
            (bbox.width() as f32).max(1.0),
            (bbox.height() as f32).max(1.0),
        ),
    );
    ClipGeometry::Path {
        bounds,
        path: transformed,
        fill_rule,
    }
}

/// Resolve a circle/ellipse radius against the reference box.
fn resolve_shape_radius(r: &ShapeRadius, w: f32, h: f32, space: ClipSpace) -> f32 {
    match r {
        ShapeRadius::Value(lop) => match lop {
            LengthOrPercent::Length(l) => l.get(),
            LengthOrPercent::Percent(p) => p * space.uniform_scale(),
        },
        ShapeRadius::ClosestSide => w.min(h) / 2.0,
        ShapeRadius::FarthestSide => w.max(h) / 2.0,
        ShapeRadius::Corner => ((w / 2.0).powi(2) + (h / 2.0).powi(2)).sqrt(),
    }
}

/// Resolve an inline CSS basic-shape clip against the element's fill bounding box (the reference box) into native clip geometry.
pub(crate) fn basic_shape_clip_geometry(
    shape: &BasicShapeClip,
    svg_origin: LayoutPoint,
    bbox: Option<LayoutRect>,
) -> Option<ClipGeometry> {
    let bbox = bbox?;
    let space = ClipSpace::new(svg_origin, ClipPathUnits::ObjectBoundingBox, Some(bbox));
    let w = space.sx;
    let h = space.sy;

    // Resolve a horizontal coordinate: a length is measured from the box origin, a percentage is a fraction of the box width plus the origin.
    let cx = |lop: LengthOrPercent| match lop {
        LengthOrPercent::Length(l) => space.ox + l.get(),
        LengthOrPercent::Percent(p) => space.ox + p * w,
    };
    let cy = |lop: LengthOrPercent| match lop {
        LengthOrPercent::Length(l) => space.oy + l.get(),
        LengthOrPercent::Percent(p) => space.oy + p * h,
    };

    match shape {
        BasicShapeClip::Circle {
            cx: ccx,
            cy: ccy,
            r,
        } => {
            let radius = resolve_shape_radius(r, w, h, space);
            if radius <= 0.0 {
                return None;
            }
            let (px, py) = (cx(*ccx), cy(*ccy));
            let bounds = LayoutRect::from_origin_and_size(
                LayoutPoint::new(px - radius, py - radius),
                LayoutSize::new(radius * 2.0, radius * 2.0),
            );
            Some(ClipGeometry::RoundedRect {
                bounds,
                radii: all_equal_radius(radius, radius),
            })
        },
        BasicShapeClip::Ellipse {
            cx: ccx,
            cy: ccy,
            rx,
            ry,
        } => {
            let rx_len = resolve_shape_radius(rx, w, h, space);
            let ry_len = resolve_shape_radius(ry, w, h, space);
            if rx_len <= 0.0 || ry_len <= 0.0 {
                return None;
            }
            let (px, py) = (cx(*ccx), cy(*ccy));
            let bounds = LayoutRect::from_origin_and_size(
                LayoutPoint::new(px - rx_len, py - ry_len),
                LayoutSize::new(rx_len * 2.0, ry_len * 2.0),
            );
            Some(ClipGeometry::RoundedRect {
                bounds,
                radii: all_equal_radius(rx_len, ry_len),
            })
        },
        BasicShapeClip::Inset {
            top,
            right,
            bottom,
            left,
            rx,
            ry,
        } => {
            let top_len = top.resolve(h);
            let bottom_len = bottom.resolve(h);
            let left_len = left.resolve(w);
            let right_len = right.resolve(w);
            let inner_w = w - left_len - right_len;
            let inner_h = h - top_len - bottom_len;
            if inner_w <= 0.0 || inner_h <= 0.0 {
                return None;
            }
            let bounds = LayoutRect::from_origin_and_size(
                LayoutPoint::new(space.ox + left_len, space.oy + top_len),
                LayoutSize::new(inner_w, inner_h),
            );
            let rx_len = rx.resolve(w).clamp(0.0, inner_w / 2.0);
            let ry_len = ry.resolve(h).clamp(0.0, inner_h / 2.0);
            if rx_len <= 0.0 || ry_len <= 0.0 {
                Some(ClipGeometry::Rect { bounds })
            } else {
                Some(ClipGeometry::RoundedRect {
                    bounds,
                    radii: all_equal_radius(rx_len, ry_len),
                })
            }
        },
        BasicShapeClip::Polygon { points, fill_rule } => {
            if points.len() < 3 {
                return None;
            }
            let mut bez = kurbo::BezPath::new();
            for (i, p) in points.iter().enumerate() {
                let (px, py) = (cx(p.x) as f64, cy(p.y) as f64);
                if i == 0 {
                    bez.move_to((px, py));
                } else {
                    bez.line_to((px, py));
                }
            }
            bez.close_path();
            Some(clip_path_geometry(
                &bez,
                ClipSpace {
                    sx: 1.0,
                    sy: 1.0,
                    ox: 0.0,
                    oy: 0.0,
                },
                *fill_rule,
            ))
        },
        BasicShapeClip::Path { path, fill_rule } => {
            let bez = path_data_to_bez(path);
            if bez.elements().is_empty() {
                return None;
            }
            // The path coordinates are already in user units and are re-anchored to the reference-box origin (no percentage scaling).
            let no_scale = ClipSpace {
                sx: 1.0,
                sy: 1.0,
                ox: space.ox,
                oy: space.oy,
            };
            Some(clip_path_geometry(&bez, no_scale, *fill_rule))
        },
    }
}

/// Merge multiple clip geometries into a single union clip path.
pub(crate) fn union_clip_geometry(geometries: &[ClipGeometry]) -> Option<ClipGeometry> {
    let mut merged = kurbo::BezPath::new();
    let mut any = false;
    for geometry in geometries {
        let Some(clip) = clip_geometry_to_complex_clip(geometry) else {
            continue;
        };
        for el in clip.path.elements() {
            match el {
                kurbo::PathEl::MoveTo(p) => merged.move_to(*p),
                kurbo::PathEl::LineTo(p) => merged.line_to(*p),
                kurbo::PathEl::QuadTo(c, p) => merged.quad_to(*c, *p),
                kurbo::PathEl::CurveTo(c1, c2, p) => merged.curve_to(*c1, *c2, *p),
                kurbo::PathEl::ClosePath => merged.close_path(),
            }
        }
        any = true;
    }
    if !any {
        return None;
    }
    let bbox = merged.bounding_box();
    let bounds = LayoutRect::from_origin_and_size(
        LayoutPoint::new(bbox.x0 as f32, bbox.y0 as f32),
        LayoutSize::new(
            (bbox.width() as f32).max(1.0),
            (bbox.height() as f32).max(1.0),
        ),
    );
    Some(ClipGeometry::Path {
        bounds,
        path: merged,
        fill_rule: FillRule::NonZero,
    })
}

/// Build a BorderRadius with the same (rx, ry) on all four corners.
pub(crate) fn all_equal_radius(rx: f32, ry: f32) -> BorderRadius {
    BorderRadius {
        top_left: LayoutSize::new(rx, ry),
        top_right: LayoutSize::new(rx, ry),
        bottom_left: LayoutSize::new(rx, ry),
        bottom_right: LayoutSize::new(rx, ry),
    }
}
