/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Rendering for SVG `<path>` (vello_cpu rasterization or native primitives).

use std::hash::{Hash, Hasher};

use euclid::Transform2D;
use kurbo::{BezPath, PathEl, Point as KurboPoint, Shape};
use vello_cpu::color::{AlphaColor, ColorSpaceTag, DynamicColor, Srgb};
use vello_cpu::peniko::{ColorStop, ColorStops, Extend, Gradient, InterpolationAlphaSpace};
use webrender_api::DisplayListBuilder;
use webrender_api::units::{LayoutPoint, LayoutRect};

use crate::model::document::{
    AspectAlign, Defs, GradientDef, GradientLength, GradientUnits, MeetOrSlice, PatternContentUnits,
    PatternDef, PatternLength, PatternUnits, SpreadMethod,
};
use crate::model::transform::TransformOp;
use crate::model::element::shape::Path;
use crate::model::style::paint_servers::PaintServer;
use crate::model::style::{ColorInterpolation, FillParams, FillRule, LineCap, LineJoin, StrokeParams};
use crate::render::geometry::{ComplexClip, path_data_to_bez};
use crate::render::renderer::{
    Render, RenderContext, color_interpolation, fill_rule, non_scaling_stroke, transform,
};
use crate::{CachedRaster, RasterSink, RasterizedImage};

/// Maximum pixmap size (in device pixels) for a cacheable uncropped raster.
const MAX_UNCROPPED_RASTER_PIXELS: f64 = 4_194_304.0;
/// Hard caps applied to every CPU raster before allocation (even when uncropped/clipped).
const MAX_RASTER_DIM: u16 = 4096;
const MAX_RASTER_PIXELS: u64 = 4_194_304;

/// Tolerance for flattening bezier curves into line segments.
const FLATTEN_TOLERANCE: f64 = 0.1;

/// Hashes into two independent 64-bit fingerprints in one pass (process-randomized
/// SipHash + randomized-seed FNV-1a) so cache keys cannot be precomputed offline.
struct DualHasher {
    primary: std::collections::hash_map::DefaultHasher,
    secondary: u64,
}

impl DualHasher {
    fn new() -> Self {
        static SECONDARY_SEED: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
            let mut hasher = crate::random_hasher();
            0x9e37_79b9_7f4a_7c15u64.hash(&mut hasher);
            hasher.finish()
        });
        Self {
            primary: crate::random_hasher(),
            secondary: *SECONDARY_SEED,
        }
    }

    fn secondary(&self) -> u64 {
        self.secondary
    }
}

impl Hasher for DualHasher {
    fn write(&mut self, bytes: &[u8]) {
        self.primary.write(bytes);
        for &b in bytes {
            self.secondary ^= u64::from(b);
            self.secondary = self.secondary.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish(&self) -> u64 {
        self.primary.finish()
    }
}

/// A resolved paint for rasterization — either a solid color or a gradient.
pub(crate) enum ResolvedPaint {
    Solid(AlphaColor<Srgb>),
    /// A gradient plus an optional paint transform.
    Gradient(Gradient, Option<vello_cpu::kurbo::Affine>),
}

/// Renders an SVG `<path>` via vello_cpu (solid or gradient, preserving curves).
impl Render for Path {
    fn render(&self, ctx: &mut RenderContext) {
        // Round-trip the model path back into kurbo space for the native/bez pipeline.
        let bez = path_data_to_bez(&self.path);

        if ctx.native_rendering {
            // Pattern content: render natively so reference frames apply.
            let has_close = bez
                .elements()
                .iter()
                .any(|e| matches!(e, PathEl::ClosePath));
            let fill_rule = fill_rule(ctx);
            let subpaths = flatten_subpaths(&bez);
            let stroke_before_fill = crate::render::renderer::paint_order_stroke_before_fill(ctx);
            let has_stroke = ctx.style.stroke.is_some();
            let has_fill = has_close && ctx.style.fill.is_some();

            if stroke_before_fill {
                if has_stroke {
                    for subpath in &subpaths {
                        if subpath.len() >= 2 {
                            crate::render::renderer::polyline::render_native_stroke(subpath, ctx);
                        }
                    }
                }
                if has_fill {
                    let all: Vec<KurboPoint> = subpaths.iter().flatten().copied().collect();
                    if all.len() >= 3 {
                        crate::render::renderer::polyline::render_native_fill(&all, ctx, fill_rule);
                    }
                }
            } else {
                if has_fill {
                    let all: Vec<KurboPoint> = subpaths.iter().flatten().copied().collect();
                    if all.len() >= 3 {
                        crate::render::renderer::polyline::render_native_fill(&all, ctx, fill_rule);
                    }
                }
                if has_stroke {
                    for subpath in &subpaths {
                        if subpath.len() >= 2 {
                            crate::render::renderer::polyline::render_native_stroke(subpath, ctx);
                        }
                    }
                }
            }
            return;
        }

        // CPU-rasterized shapes bypass reference frames, so fold the nested viewBox translation into the raster position explicitly.
        let raster_origin = LayoutPoint::new(
            ctx.svg_origin.x + ctx.raster_offset.x,
            ctx.svg_origin.y + ctx.raster_offset.y,
        );
        rasterize_bez(
            &bez,
            ctx.style.fill.as_ref(),
            ctx.style.stroke.as_ref(),
            ctx.style.opacity.get(),
            &raster_origin,
            ctx.viewbox_scale,
            ctx.device_scale,
            Transform2D::identity(),
            non_scaling_stroke(ctx),
            None,
            &[],
            ctx.wr,
            ctx.sink,
            None,
            self.path_length,
            ctx.defs,
            color_interpolation(ctx),
            false,
        );
    }
}

/// Map an SVG [`LineCap`] to kurbo's [`Cap`].
pub(crate) fn line_cap_to_kurbo(cap: LineCap) -> vello_cpu::kurbo::Cap {
    match cap {
        LineCap::Butt => vello_cpu::kurbo::Cap::Butt,
        LineCap::Round => vello_cpu::kurbo::Cap::Round,
        LineCap::Square => vello_cpu::kurbo::Cap::Square,
    }
}

/// Map an SVG [`LineJoin`] to kurbo's [`Join`].
pub(crate) fn line_join_to_kurbo(join: LineJoin) -> vello_cpu::kurbo::Join {
    match join {
        LineJoin::Miter | LineJoin::MiterClip => vello_cpu::kurbo::Join::Miter,
        LineJoin::Round | LineJoin::Arcs => vello_cpu::kurbo::Join::Round,
        LineJoin::Bevel => vello_cpu::kurbo::Join::Bevel,
    }
}

/// Convert an euclid `Transform2D` to a kurbo `Affine`.
pub(crate) fn transform_to_affine(xform: &Transform2D<f32, (), ()>) -> vello_cpu::kurbo::Affine {
    // euclid (column-vector): x' = m11·x + m21·y + m31, y' = m12·x + m22·y + m32 kurbo Affine (augmented): | a c e | x' = a·x + c·y + e | b d f | y' = b·x ...
    vello_cpu::kurbo::Affine::new([
        xform.m11 as f64,
        xform.m12 as f64,
        xform.m21 as f64,
        xform.m22 as f64,
        xform.m31 as f64,
        xform.m32 as f64,
    ])
}

/// Rasterize a `BezPath` (solid fill/stroke or gradient) via vello_cpu into a [`RasterizedImage`], uploaded and pushed inline through `sink`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rasterize_bez(
    bez: &BezPath,
    fill: Option<&FillParams>,
    stroke: Option<&StrokeParams>,
    node_opacity: f32,
    svg_origin: &LayoutPoint,
    viewbox_scale: (f32, f32),
    scale: f32,
    node_xform: Transform2D<f32, (), ()>,
    non_scaling_stroke: bool,
    clip_rect: Option<LayoutRect>,
    complex_clips: &[ComplexClip],
    wr: &mut DisplayListBuilder,
    sink: &RasterSink,
    alpha_mask: Option<&crate::render::effects::mask::MaskRaster>,
    path_length: Option<f32>,
    defs: Defs<'_>,
    shape_ci: ColorInterpolation,
    subpixel_origin: bool,
) {
    let Some((bez_scaled, geometry)) = raster_geometry(
        bez,
        stroke,
        svg_origin,
        viewbox_scale,
        scale,
        node_xform,
        non_scaling_stroke,
        clip_rect,
        subpixel_origin,
    ) else {
        return;
    };

    // Phase 1 raster cache: identical shape content is rasterized once.
    // Pattern paints are excluded because a tile depends on an arbitrary nested subtree.
    let fill_uses_pattern = fill
        .and_then(|f| f.paint_server.as_ref())
        .is_some_and(|paint| paint_uses_pattern(paint, defs));
    let stroke_uses_pattern = stroke
        .and_then(|s| s.paint_server.as_ref())
        .is_some_and(|paint| paint_uses_pattern(paint, defs));
    let cacheable = sink.raster_cache.is_some() &&
        complex_clips.is_empty() &&
        alpha_mask.is_none() &&
        !subpixel_origin &&
        !fill_uses_pattern &&
        !stroke_uses_pattern;
    let cache_keys = cacheable.then(|| {
        raster_content_keys(
            bez,
            fill,
            stroke,
            node_opacity,
            viewbox_scale,
            scale,
            node_xform,
            non_scaling_stroke,
            path_length,
            shape_ci,
            defs,
            clip_rect,
            svg_origin,
            geometry.cropped,
        )
    });
    if let (Some(cache), Some((key, key_check))) = (sink.raster_cache, cache_keys) &&
        let Some(cached) = cache.get(key) &&
        cached.width == u32::from(geometry.width) &&
        cached.height == u32::from(geometry.height) &&
        cached.scale == scale &&
        cached.key_check == key_check
    {
        sink.emit(
            wr,
            RasterizedImage {
                x: svg_origin.x + geometry.origin_x as f32,
                y: svg_origin.y + geometry.origin_y as f32,
                width: cached.width,
                height: cached.height,
                scale,
                data: std::sync::Arc::clone(&cached.data),
                content_hash: cached.content_hash,
                clip: clip_rect,
            },
        );
        return;
    }

    let RasterGeometry {
        origin_x,
        origin_y,
        width: w,
        height: h,
        css_w,
        css_h,
        bbox,
        stroke_scale,
        cropped,
    } = geometry;
    let translate_x = -origin_x * scale as f64;
    let translate_y = -origin_y * scale as f64;

    let mut context = vello_cpu::RenderContext::new_with(
        w,
        h,
        vello_cpu::RenderSettings {
            num_threads: 0,
            ..Default::default()
        },
    );
    let mut resources = vello_cpu::Resources::new();
    let mut target = vello_cpu::Pixmap::new(w, h);

    // Scale to device resolution, then offset the path so it sits inside the device-resolution pixmap.
    let mut bez_local = bez_scaled;
    bez_local.apply_affine(vello_cpu::kurbo::Affine::scale_non_uniform(
        scale as f64,
        scale as f64,
    ));
    bez_local.apply_affine(vello_cpu::kurbo::Affine::translate((
        translate_x,
        translate_y,
    )));

    // Apply polygon/path clip-paths (and complex mask shapes) as vello clip paths.
    for clip in complex_clips {
        let mut clip_local = clip.path.clone();
        clip_local.apply_affine(vello_cpu::kurbo::Affine::scale_non_uniform(
            viewbox_scale.0 as f64,
            viewbox_scale.1 as f64,
        ));
        clip_local.apply_affine(vello_cpu::kurbo::Affine::scale_non_uniform(
            scale as f64,
            scale as f64,
        ));
        clip_local.apply_affine(vello_cpu::kurbo::Affine::translate((
            translate_x,
            translate_y,
        )));
        context.set_fill_rule(match clip.fill_rule {
            FillRule::NonZero => vello_cpu::peniko::Fill::NonZero,
            FillRule::EvenOdd => vello_cpu::peniko::Fill::EvenOdd,
        });
        context.push_clip_path(&clip_local);
    }

    if let Some(f) = fill {
        if let Some(paint) = resolve_fill_paint(
            f,
            css_w as f32,
            css_h as f32,
            viewbox_scale,
            &bbox,
            node_opacity,
            defs,
            shape_ci,
        ) {
            context.set_fill_rule(match f.fill_rule {
                FillRule::NonZero => vello_cpu::peniko::Fill::NonZero,
                FillRule::EvenOdd => vello_cpu::peniko::Fill::EvenOdd,
            });
            apply_paint(&mut context, scale_paint(paint, scale as f64));
            context.fill_path(&bez_local);
        }
    }

    if let Some(s) = stroke {
        if let Some(paint) = resolve_stroke_paint(
            s,
            css_w as f32,
            css_h as f32,
            viewbox_scale,
            &bbox,
            node_opacity,
            defs,
            shape_ci,
        ) {
            apply_paint(&mut context, scale_paint(paint, scale as f64));
            let mut vello_stroke =
                vello_cpu::kurbo::Stroke::new(s.width.get() as f64 * stroke_scale as f64)
                    .with_caps(line_cap_to_kurbo(s.line_cap))
                    .with_join(line_join_to_kurbo(s.line_join))
                    .with_miter_limit(s.miter_limit.max(1.0) as f64);
            // Dash lengths/offset are in user units, so scale them by the same factor as the path (viewBox scale × node-transform scale × device scale) before ...
            if let Some(dashes) = &s.dash_array {
                // SVG 2 `pathLength`: calibrate dash lengths/offset by the ratio of the actual path length to the author-specified length, so the dash pattern spans ...
                let calibration = match path_length {
                    Some(pl) if pl > 0.0 && pl.is_finite() => {
                        (bez.perimeter(FLATTEN_TOLERANCE) / pl as f64).max(1e-6)
                    },
                    _ => 1.0,
                };
                let dash_scale = stroke_scale as f64 * calibration;
                let pattern: Vec<f64> = dashes.iter().map(|d| *d as f64 * dash_scale).collect();
                vello_stroke =
                    vello_stroke.with_dashes(s.dash_offset as f64 * dash_scale, &pattern);
            }
            context.set_stroke(vello_stroke);
            context.stroke_path(&bez_local);
        }
    }

    context.flush();
    context.render(&mut target, &mut resources);

    let mut rgba: Vec<u8> = target
        .data()
        .iter()
        .flat_map(|p| [p.r, p.g, p.b, p.a])
        .collect();

    // Position and size of the raster in the target space (the space of `svg_origin`), before any sub-viewport clip is applied.
    let mut raster_x = svg_origin.x + origin_x as f32;
    let mut raster_y = svg_origin.y + origin_y as f32;
    let mut raster_w = w as u32;
    let mut raster_h = h as u32;

    // Clip the raster to the sub-viewport rect (when present), cropping the pixmap data and repositioning it so only the visible part remains.
    if cropped && let Some(clip) = clip_rect {
        let css_w = raster_w as f32 / scale;
        let css_h = raster_h as f32 / scale;
        let cx0 = raster_x.max(clip.min.x);
        let cy0 = raster_y.max(clip.min.y);
        let cx1 = (raster_x + css_w).min(clip.max.x);
        let cy1 = (raster_y + css_h).min(clip.max.y);
        if cx0 >= cx1 || cy0 >= cy1 {
            return;
        }
        let px0 = ((cx0 - raster_x) * scale).floor() as u32;
        let py0 = ((cy0 - raster_y) * scale).floor() as u32;
        let px1 = (((cx1 - raster_x) * scale).ceil() as u32).min(raster_w);
        let py1 = (((cy1 - raster_y) * scale).ceil() as u32).min(raster_h);
        let cw = px1 - px0;
        let ch = py1 - py0;

        let mut cropped = Vec::with_capacity((cw * ch * 4) as usize);
        for row in py0..py1 {
            let start = (row * raster_w + px0) as usize * 4;
            let end = (row * raster_w + px1) as usize * 4;
            cropped.extend_from_slice(&rgba[start..end]);
        }
        rgba = cropped;
        raster_x += px0 as f32 / scale;
        raster_y += py0 as f32 / scale;
        raster_w = cw;
        raster_h = ch;
    }

    // Multiply the content's alpha by a rasterized luminance/alpha mask.
    if let Some(mask) = alpha_mask {
        let mask_w = mask.width as usize;
        for row in 0..raster_h {
            for col in 0..raster_w {
                let idx = ((row * raster_w + col) * 4) as usize;
                let lx = raster_x + (col as f32 + 0.5) / scale;
                let ly = raster_y + (row as f32 + 0.5) / scale;
                let mx = (lx - mask.x) * mask.scale;
                let my = (ly - mask.y) * mask.scale;
                let mask_alpha: f32 = if !mx.is_finite() ||
                    !my.is_finite() ||
                    mx < 0.0 ||
                    my < 0.0 ||
                    mx >= mask.width as f32 ||
                    my >= mask.height as f32
                {
                    0.0
                } else {
                    let mxi = mx as usize;
                    let myi = my as usize;
                    mask.data
                        .get(((myi * mask_w + mxi) * 4) + 3)
                        .copied()
                        .unwrap_or(0) as f32 / 255.0
                };
                // `rgba` is premultiplied (vello_cpu produces premultiplied pixels, and the raster is uploaded as PremultipliedAlpha), so scaling the mask into the ...
                rgba[idx + 0] = (rgba[idx + 0] as f32 * mask_alpha).round() as u8;
                rgba[idx + 1] = (rgba[idx + 1] as f32 * mask_alpha).round() as u8;
                rgba[idx + 2] = (rgba[idx + 2] as f32 * mask_alpha).round() as u8;
                rgba[idx + 3] = (rgba[idx + 3] as f32 * mask_alpha).round() as u8;
            }
        }
    }

    let hash = crate::hash_pixel_bytes(&rgba);

    // Store the pixels for reuse (Phase 1 raster cache), sharing the same allocation with the image-cache upload below.
    let data = std::sync::Arc::new(rgba);
    if let (Some(cache), Some((key, key_check))) = (sink.raster_cache, cache_keys) {
        cache.put(
            key,
            std::sync::Arc::new(CachedRaster {
                width: raster_w,
                height: raster_h,
                scale,
                content_hash: hash,
                key_check,
                data: std::sync::Arc::clone(&data),
            }),
        );
    }

    sink.emit(
        wr,
        RasterizedImage {
            x: raster_x,
            y: raster_y,
            width: raster_w,
            height: raster_h,
            scale,
            data,
            content_hash: hash,
            clip: clip_rect,
        },
    );
}

/// Set the resolved paint on the render context.
pub(crate) fn apply_paint(context: &mut vello_cpu::RenderContext, paint: ResolvedPaint) {
    match paint {
        ResolvedPaint::Solid(c) => {
            context.reset_paint_transform();
            context.set_paint(c);
        },
        ResolvedPaint::Gradient(g, transform) => {
            context.set_paint(g);
            match transform {
                Some(t) => context.set_paint_transform(t),
                None => context.reset_paint_transform(),
            }
        },
    }
}

/// Scale a resolved paint's gradient geometry into device space.
pub(crate) fn scale_paint(mut paint: ResolvedPaint, scale: f64) -> ResolvedPaint {
    if let ResolvedPaint::Gradient(g, transform) = &mut paint {
        scale_gradient(g, scale);
        // The paint transform lives in the same space as the gradient geometry, so it must scale to device space too.
        if let Some(t) = transform {
            let uniform = vello_cpu::kurbo::Affine::scale(scale);
            *t = uniform * *t * vello_cpu::kurbo::Affine::scale(1.0 / scale);
        }
    }
    paint
}

/// Scale a gradient's endpoints/radius by `scale` (device pixel ratio).
fn scale_gradient(gradient: &mut Gradient, scale: f64) {
    use vello_cpu::peniko::GradientKind;
    match &mut gradient.kind {
        GradientKind::Linear(pos) => {
            pos.start.x *= scale;
            pos.start.y *= scale;
            pos.end.x *= scale;
            pos.end.y *= scale;
        },
        GradientKind::Radial(pos) => {
            pos.start_center.x *= scale;
            pos.start_center.y *= scale;
            pos.start_radius = (pos.start_radius as f64 * scale) as f32;
            pos.end_center.x *= scale;
            pos.end_center.y *= scale;
            pos.end_radius = (pos.end_radius as f64 * scale) as f32;
        },
        GradientKind::Sweep(_) => {},
    }
}

/// Resolve a fill to a concrete paint (solid color or gradient).
pub(crate) fn resolve_fill_paint(
    fill: &FillParams,
    w: f32,
    h: f32,
    viewbox_scale: (f32, f32),
    bbox: &kurbo::Rect,
    node_opacity: f32,
    defs: Defs<'_>,
    shape_ci: ColorInterpolation,
) -> Option<ResolvedPaint> {
    resolve_paint(
        &fill.paint_server,
        fill.opacity.get(),
        node_opacity,
        w,
        h,
        viewbox_scale,
        bbox,
        defs,
        shape_ci,
    )
}

/// Resolve a stroke to a concrete paint (solid color or gradient).
pub(crate) fn resolve_stroke_paint(
    stroke: &StrokeParams,
    w: f32,
    h: f32,
    viewbox_scale: (f32, f32),
    bbox: &kurbo::Rect,
    node_opacity: f32,
    defs: Defs<'_>,
    shape_ci: ColorInterpolation,
) -> Option<ResolvedPaint> {
    resolve_paint(
        &stroke.paint_server,
        stroke.opacity.get(),
        node_opacity,
        w,
        h,
        viewbox_scale,
        bbox,
        defs,
        shape_ci,
    )
}

/// Shared paint-server resolution for fill and stroke, which differ only in their per-paint opacity.
fn resolve_paint(
    paint_server: &Option<PaintServer>,
    paint_opacity: f32,
    node_opacity: f32,
    w: f32,
    h: f32,
    viewbox_scale: (f32, f32),
    bbox: &kurbo::Rect,
    defs: Defs<'_>,
    shape_ci: ColorInterpolation,
) -> Option<ResolvedPaint> {
    let resolved = paint_server.as_ref().and_then(|p| defs.resolve_paint_server(p));
    match &resolved {
        Some(PaintServer::Gradient(def)) => {
            let (mut gradient, transform) =
                gradient_def_to_peniko(def.as_ref(), w, h, viewbox_scale, bbox, shape_ci)?;
            // Gradients carry their alpha in the stop colors, so `fill-opacity`/ `stroke-opacity`/`opacity` must be folded in by scaling every stop's premultiplied ...
            scale_gradient_opacity(&mut gradient, paint_opacity * node_opacity);
            Some(ResolvedPaint::Gradient(gradient, transform))
        },
        Some(PaintServer::Solid(color)) => Some(ResolvedPaint::Solid(vello_color(
            color,
            paint_opacity * node_opacity,
        ))),
        // Pattern content is tiled by the native renderer; `context-fill`/ `context-stroke` and broken references rasterize as no paint.
        Some(PaintServer::Pattern(_)) |
        Some(PaintServer::Ref { .. }) |
        Some(PaintServer::ContextFill) |
        Some(PaintServer::ContextStroke) |
        None => None,
    }
}

/// Convert a [`GradientDef`] to a [`Gradient`] for rasterization.
fn gradient_def_to_peniko(
    def: &GradientDef,
    w: f32,
    h: f32,
    viewbox_scale: (f32, f32),
    bbox: &kurbo::Rect,
    shape_ci: ColorInterpolation,
) -> Option<(Gradient, Option<vello_cpu::kurbo::Affine>)> {
    match def {
        GradientDef::Linear(lg) => Some((
            linear_to_peniko(lg, w, h, viewbox_scale, bbox, shape_ci),
            None,
        )),
        GradientDef::Radial(rg) => radial_to_peniko(rg, w, h, viewbox_scale, bbox, shape_ci),
    }
}

/// Convert a linear gradient to a [`Gradient`] in pixmap-local coordinates.
fn linear_to_peniko(
    lg: &crate::model::document::LinearGradient,
    w: f32,
    h: f32,
    viewbox_scale: (f32, f32),
    bbox: &kurbo::Rect,
    shape_ci: ColorInterpolation,
) -> Gradient {
    let (x1, y1, x2, y2) = match lg.units {
        GradientUnits::ObjectBoundingBox => {
            // Project in the normalized object-bounding-box space (Chrome's behavior): non-uniform bbox scaling does not preserve perpendicular projection, so ...
            let (x1, y1, x2, y2) =
                crate::render::renderer::gradient::object_bbox_linear_fractions(lg);
            crate::render::renderer::gradient::object_bbox_linear_endpoints(
                x1, y1, x2, y2, 0.0, 0.0, w, h,
            )
        },
        GradientUnits::UserSpaceOnUse => (
            lg.x1.to_user_space(w) * viewbox_scale.0 - bbox.x0 as f32,
            lg.y1.to_user_space(h) * viewbox_scale.1 - bbox.y0 as f32,
            lg.x2.to_user_space(w) * viewbox_scale.0 - bbox.x0 as f32,
            lg.y2.to_user_space(h) * viewbox_scale.1 - bbox.y0 as f32,
        ),
    };
    let mut g = Gradient::new_linear(
        vello_cpu::kurbo::Point::new(x1 as f64, y1 as f64),
        vello_cpu::kurbo::Point::new(x2 as f64, y2 as f64),
    );
    g.extend = spread_to_extend(lg.spread_method);
    g.stops = stops_to_colorstops(&lg.stops);
    g.interpolation_cs = gradient_ci_to_tag(resolve_gradient_ci(lg.color_interpolation, shape_ci));
    // SVG gradients interpolate stop colors in *unpremultiplied* (straight) alpha space, unlike CSS `linear-gradient()` which premultiplies.
    g.interpolation_alpha_space = InterpolationAlphaSpace::Unpremultiplied;
    g
}

/// Convert a radial gradient to a [`Gradient`]: in pixmap-local coordinates, or — when it carries a `gradientTransform` — in its own coordinate space ...
fn radial_to_peniko(
    rg: &crate::model::document::RadialGradient,
    w: f32,
    h: f32,
    viewbox_scale: (f32, f32),
    bbox: &kurbo::Rect,
    shape_ci: ColorInterpolation,
) -> Option<(Gradient, Option<vello_cpu::kurbo::Affine>)> {
    // `gradientTransform` is a general affine: under it the gradient circle can become a rotated ellipse, which the circle-plus-axis-aligned-scale encoding ...
    if !rg.transform.is_empty() {
        return transformed_radial_to_peniko(rg, w, h, viewbox_scale, bbox, shape_ci);
    }

    // Resolve the center, focal point, outer radii, and focal radius into the pixmap-local (bbox-relative) space.
    let (cx, cy, rx, ry, fx, fy, fr) = match rg.units {
        GradientUnits::ObjectBoundingBox => (
            rg.cx.to_object_bbox() * w,
            rg.cy.to_object_bbox() * h,
            rg.r.to_object_bbox() * w,
            rg.r.to_object_bbox() * h,
            rg.fx.to_object_bbox() * w,
            rg.fy.to_object_bbox() * h,
            rg.fr.to_object_bbox() * w,
        ),
        GradientUnits::UserSpaceOnUse => {
            let nd = crate::render::renderer::gradient::normalized_diagonal(w, h);
            let r = rg.r.to_user_space(nd) * viewbox_scale.0;
            (
                rg.cx.to_user_space(w) * viewbox_scale.0 - bbox.x0 as f32,
                rg.cy.to_user_space(h) * viewbox_scale.1 - bbox.y0 as f32,
                r,
                r,
                rg.fx.to_user_space(w) * viewbox_scale.0 - bbox.x0 as f32,
                rg.fy.to_user_space(h) * viewbox_scale.1 - bbox.y0 as f32,
                rg.fr.to_user_space(nd) * viewbox_scale.0,
            )
        },
    };

    // peniko's `Gradient` models only circular radii, so an ellipse (rx != ry) is expressed as a circle of radius `rx` plus a paint transform that scales ...
    let is_ellipse = rx > 0.0 && ry > 0.0 && (rx - ry).abs() > f32::EPSILON;
    let paint_transform = if is_ellipse {
        let k = (ry / rx) as f64;
        Some(
            vello_cpu::kurbo::Affine::translate((cx as f64, cy as f64)) *
                vello_cpu::kurbo::Affine::scale_non_uniform(1.0, k) *
                vello_cpu::kurbo::Affine::translate((-cx as f64, -cy as f64)),
        )
    } else {
        None
    };
    let (focal_x, focal_y) = if is_ellipse {
        (fx, cy + (fy - cy) * (rx / ry))
    } else {
        (fx, fy)
    };

    Some(radial_gradient(
        rg,
        vello_cpu::kurbo::Point::new(focal_x as f64, focal_y as f64),
        fr,
        vello_cpu::kurbo::Point::new(cx as f64, cy as f64),
        rx,
        shape_ci,
        paint_transform,
    ))
}

/// [`radial_to_peniko`] for a gradient carrying a `gradientTransform`.
fn transformed_radial_to_peniko(
    rg: &crate::model::document::RadialGradient,
    w: f32,
    h: f32,
    viewbox_scale: (f32, f32),
    bbox: &kurbo::Rect,
    shape_ci: ColorInterpolation,
) -> Option<(Gradient, Option<vello_cpu::kurbo::Affine>)> {
    let gradient_transform =
        transform_to_affine(&transform::compute_transform_matrix(&rg.transform));
    let ((cx, cy, r), (fx, fy, fr), placement) = match rg.units {
        GradientUnits::ObjectBoundingBox => (
            (
                rg.cx.to_object_bbox(),
                rg.cy.to_object_bbox(),
                rg.r.to_object_bbox(),
            ),
            (
                rg.fx.to_object_bbox(),
                rg.fy.to_object_bbox(),
                rg.fr.to_object_bbox(),
            ),
            vello_cpu::kurbo::Affine::scale_non_uniform(w as f64, h as f64) * gradient_transform,
        ),
        GradientUnits::UserSpaceOnUse => {
            let nd = crate::render::renderer::gradient::normalized_diagonal(w, h);
            (
                (
                    rg.cx.to_user_space(w),
                    rg.cy.to_user_space(h),
                    rg.r.to_user_space(nd),
                ),
                (
                    rg.fx.to_user_space(w),
                    rg.fy.to_user_space(h),
                    rg.fr.to_user_space(nd),
                ),
                vello_cpu::kurbo::Affine::translate((-bbox.x0, -bbox.y0))
                    * vello_cpu::kurbo::Affine::scale_non_uniform(
                        viewbox_scale.0 as f64,
                        viewbox_scale.1 as f64,
                    )
                    * gradient_transform,
            )
        },
    };
    // A non-invertible placement leaves no gradient space to sample from; as in Chrome, such a gradient paints nothing.
    if !placement.is_finite() || placement.determinant() == 0.0 {
        return None;
    }
    Some(radial_gradient(
        rg,
        vello_cpu::kurbo::Point::new(fx as f64, fy as f64),
        fr,
        vello_cpu::kurbo::Point::new(cx as f64, cy as f64),
        r,
        shape_ci,
        Some(placement),
    ))
}

/// Build the peniko [`Gradient`] whose radial geometry — focal point, focal radius, center and outer radius — is given in the space the gradient is ...
fn radial_gradient(
    rg: &crate::model::document::RadialGradient,
    focal: vello_cpu::kurbo::Point,
    fr: f32,
    center: vello_cpu::kurbo::Point,
    r: f32,
    shape_ci: ColorInterpolation,
    paint_transform: Option<vello_cpu::kurbo::Affine>,
) -> (Gradient, Option<vello_cpu::kurbo::Affine>) {
    let mut g = Gradient::new_two_point_radial(
        focal,
        fr.max(0.0), // focal radius (fr); clamp negative to 0 per SVG 2
        center,
        r,
    );
    g.extend = spread_to_extend(rg.spread_method);
    g.stops = stops_to_colorstops(&rg.stops);
    g.interpolation_cs = gradient_ci_to_tag(resolve_gradient_ci(rg.color_interpolation, shape_ci));
    // Same as `linear_to_peniko`: SVG radial gradients interpolate stop colors in unpremultiplied (straight) alpha space, matching Chrome/Skia.
    g.interpolation_alpha_space = InterpolationAlphaSpace::Unpremultiplied;
    (g, paint_transform)
}

/// The effective color-interpolation of a gradient: the gradient's own authored value wins; `auto` defers to the referencing shape's value (`shape_ci`).
fn resolve_gradient_ci(gradient_ci: ColorInterpolation, shape_ci: ColorInterpolation) -> ColorInterpolation {
    match gradient_ci {
        ColorInterpolation::Auto => shape_ci,
        other => other,
    }
}

/// Map an SVG [`ColorInterpolation`] to peniko's interpolation color space.
fn gradient_ci_to_tag(ci: ColorInterpolation) -> ColorSpaceTag {
    match ci {
        ColorInterpolation::LinearRGB => ColorSpaceTag::LinearSrgb,
        ColorInterpolation::Srgb | ColorInterpolation::Auto => ColorSpaceTag::Srgb,
    }
}

/// Convert svg-text gradient stops to peniko [`ColorStops`].
fn stops_to_colorstops(stops: &[crate::model::document::GradientStop]) -> ColorStops {
    let items: Vec<ColorStop> = stops
        .iter()
        .map(|s| ColorStop {
            offset: s.offset,
            color: DynamicColor::from_alpha_color(AlphaColor::<Srgb>::from_rgba8(
                s.color.red,
                s.color.green,
                s.color.blue,
                s.color.alpha,
            )),
        })
        .collect();
    ColorStops(items.into())
}

/// Convert an svg-text spread method to peniko [`Extend`].
fn spread_to_extend(spread: SpreadMethod) -> Extend {
    match spread {
        SpreadMethod::Pad => Extend::Pad,
        SpreadMethod::Reflect => Extend::Reflect,
        SpreadMethod::Repeat => Extend::Repeat,
    }
}

/// Scale a peniko gradient's opacity by `opacity`.
fn scale_gradient_opacity(gradient: &mut Gradient, opacity: f32) {
    if (opacity - 1.0).abs() < f32::EPSILON {
        return;
    }
    for stop in gradient.stops.iter_mut() {
        stop.color.components[3] *= opacity;
    }
}

/// Convert an `svgtypes::Color` to a vello_cpu solid paint, applying opacity.
fn vello_color(c: &svgtypes::Color, opacity: f32) -> AlphaColor<Srgb> {
    let a = (c.alpha as f32 * opacity).round().clamp(0.0, 255.0) as u8;
    AlphaColor::from_rgba8(c.red, c.green, c.blue, a)
}

/// Flatten a `BezPath` into a list of subpaths (each a sequence of points), preserving the `MoveTo` subpath boundaries so the native renderer can stroke ...
fn flatten_subpaths(path: &BezPath) -> Vec<Vec<KurboPoint>> {
    let mut subpaths: Vec<Vec<KurboPoint>> = Vec::new();
    let mut current: Vec<KurboPoint> = Vec::new();
    let mut subpath_start: Option<KurboPoint> = None;

    kurbo::flatten(
        path.elements().iter().copied(),
        FLATTEN_TOLERANCE,
        |el| match el {
            PathEl::MoveTo(p) => {
                if !current.is_empty() {
                    subpaths.push(std::mem::take(&mut current));
                }
                current.push(p);
                subpath_start = Some(p);
            },
            PathEl::LineTo(p) => {
                current.push(p);
            },
            PathEl::ClosePath => {
                if let Some(start) = subpath_start {
                    current.push(start);
                }
                subpath_start = None;
            },
            _ => {},
        },
    );

    if !current.is_empty() {
        subpaths.push(current);
    }

    subpaths
}



/// Raster placement/size for a shape, shared by rasterization and the cache-hit path (which must not rasterize but still needs the pixmap's position).
pub(crate) struct RasterGeometry {
    pub(crate) origin_x: f64,
    pub(crate) origin_y: f64,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) css_w: f32,
    pub(crate) css_h: f32,
    pub(crate) bbox: kurbo::Rect,
    pub(crate) stroke_scale: f32,
    /// Whether the pixmap was clamped to the sub-viewport.
    pub(crate) cropped: bool,
}

/// Compute the transformed path plus its raster placement and size.
#[allow(clippy::too_many_arguments)]
pub(crate) fn raster_geometry(
    bez: &BezPath,
    stroke: Option<&StrokeParams>,
    svg_origin: &LayoutPoint,
    viewbox_scale: (f32, f32),
    scale: f32,
    node_xform: Transform2D<f32, (), ()>,
    non_scaling_stroke: bool,
    clip_rect: Option<LayoutRect>,
    subpixel_origin: bool,
) -> Option<(BezPath, RasterGeometry)> {
    // Approximate scalar scale of the accumulated node transform, used to keep stroke widths/dashes proportional.
    let node_scale = (node_xform.m11 * node_xform.m22 - node_xform.m12 * node_xform.m21)
        .abs()
        .sqrt()
        .max(1e-4);
    // CSS-space scale (viewBox × node transform), used for the stroke inset that expands the layout-space bounding box.
    let css_scale = viewbox_scale.0 * node_scale;
    // Device-space scale (CSS scale × device pixel ratio), used for the stroke width/dash lengths at raster time.
    let total_scale = css_scale * scale;
    let stroke_scale = if non_scaling_stroke {
        scale
    } else {
        total_scale
    };
    // The stroke's width in the CSS space `bez_scaled` lives in: used to expand the pixmap bounds to include the (centered) stroke overhang.
    let stroke_css_scale = stroke_scale / scale;

    // Apply the node transform (full affine: translate/scale/rotate/skew), then the viewBox scale so the pixmap is rasterized at viewport resolution.
    let mut bez_scaled = bez.clone();
    bez_scaled.apply_affine(transform_to_affine(&node_xform));
    bez_scaled.apply_affine(vello_cpu::kurbo::Affine::scale_non_uniform(
        viewbox_scale.0 as f64,
        viewbox_scale.1 as f64,
    ));

    let mut bbox = bez_scaled.bounding_box();
    // Expand the pixmap to include the stroke, which is centered on the path outline and would otherwise be clipped at the fill's bounding box.
    if let Some(s) = stroke {
        let half_width = s.width.get() as f64 * stroke_css_scale as f64 / 2.0;
        let join_inset = match s.line_join {
            LineJoin::Miter | LineJoin::MiterClip => {
                half_width * (s.miter_limit.max(1.0) as f64)
            },
            _ => half_width,
        };
        let cap_inset = match s.line_cap {
            LineCap::Square => half_width * std::f64::consts::SQRT_2,
            _ => half_width,
        };
        let inset = join_inset.max(cap_inset);
        bbox = kurbo::Rect::new(
            bbox.x0 - inset,
            bbox.y0 - inset,
            bbox.x1 + inset,
            bbox.y1 + inset,
        );
    }
    // Clamp the raster bounds to the visible sub-viewport so off-screen geometry (huge coordinates / stroke widths) can't size an enormous pixmap.
    let mut cropped = false;
    if let Some(clip) = clip_rect {
        let l = kurbo::Rect::new(
            svg_origin.x as f64 + bbox.x0,
            svg_origin.y as f64 + bbox.y0,
            svg_origin.x as f64 + bbox.x1,
            svg_origin.y as f64 + bbox.y1,
        );
        let c = kurbo::Rect::new(
            clip.min.x as f64,
            clip.min.y as f64,
            clip.max.x as f64,
            clip.max.y as f64,
        );
        let inter = l.intersect(c);
        if inter.width() <= 0.0 || inter.height() <= 0.0 {
            return None;
        }
        // Prefer the *uncropped* geometry when it is small enough: its pixels no longer depend on the viewport position, so moving the shape reuses the cached ...
        let dscale = scale.max(1e-4) as f64;
        let device_area = (bbox.width() * dscale) * (bbox.height() * dscale);
        let fits_u16 = bbox.width() * dscale <= u16::MAX as f64 &&
            bbox.height() * dscale <= u16::MAX as f64;
        if device_area > MAX_UNCROPPED_RASTER_PIXELS || !fits_u16 {
            bbox = kurbo::Rect::new(
                inter.x0 - svg_origin.x as f64,
                inter.y0 - svg_origin.y as f64,
                inter.x1 - svg_origin.x as f64,
                inter.y1 - svg_origin.y as f64,
            );
            cropped = true;
        }
    }
    if bbox.width() <= 0.0 || bbox.height() <= 0.0 {
        return None;
    }
    let dscale = scale.max(1e-4) as f64;
    let (origin_x, origin_y, w, h, css_w, css_h) = if subpixel_origin {
        let dev_x0 = (bbox.x0 * dscale).floor();
        let dev_y0 = (bbox.y0 * dscale).floor();
        let dev_x1 = (bbox.x1 * dscale).ceil();
        let dev_y1 = (bbox.y1 * dscale).ceil();
        let w = (dev_x1 - dev_x0).max(1.0).min(u16::MAX as f64) as u16;
        let h = (dev_y1 - dev_y0).max(1.0).min(u16::MAX as f64) as u16;
        (
            dev_x0 / dscale,
            dev_y0 / dscale,
            w,
            h,
            w as f32 / scale.max(1e-4),
            h as f32 / scale.max(1e-4),
        )
    } else {
        // Rust float→u16 casts saturate: oversized dimensions become u16::MAX and are rejected by the MAX_RASTER_DIM/PIXELS checks below.
        let css_w = (bbox.width().ceil() as u16).max(1);
        let css_h = (bbox.height().ceil() as u16).max(1);
        (
            bbox.x0,
            bbox.y0,
            ((css_w as f32 * scale).ceil() as u16).max(1),
            ((css_h as f32 * scale).ceil() as u16).max(1),
            css_w as f32,
            css_h as f32,
        )
    };
    if w > MAX_RASTER_DIM ||
        h > MAX_RASTER_DIM ||
        (w as u64) * (h as u64) > MAX_RASTER_PIXELS
    {
        return None;
    }
    Some((
        bez_scaled,
        RasterGeometry {
            origin_x,
            origin_y,
            width: w,
            height: h,
            css_w,
            css_h,
            bbox,
            stroke_scale,
            cropped,
        },
    ))
}

/// Content fingerprint for the raster cache.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
fn raster_content_key(
    bez: &BezPath,
    fill: Option<&FillParams>,
    stroke: Option<&StrokeParams>,
    node_opacity: f32,
    viewbox_scale: (f32, f32),
    scale: f32,
    node_xform: Transform2D<f32, (), ()>,
    non_scaling_stroke: bool,
    path_length: Option<f32>,
    shape_ci: ColorInterpolation,
    defs: Defs<'_>,
    clip_rect: Option<LayoutRect>,
    svg_origin: &LayoutPoint,
    cropped: bool,
) -> u64 {
    raster_content_keys(
        bez, fill, stroke, node_opacity, viewbox_scale, scale, node_xform,
        non_scaling_stroke, path_length, shape_ci, defs, clip_rect, svg_origin,
        cropped,
    )
    .0
}

pub(crate) fn raster_content_keys(
    bez: &BezPath,
    fill: Option<&FillParams>,
    stroke: Option<&StrokeParams>,
    node_opacity: f32,
    viewbox_scale: (f32, f32),
    scale: f32,
    node_xform: Transform2D<f32, (), ()>,
    non_scaling_stroke: bool,
    path_length: Option<f32>,
    shape_ci: ColorInterpolation,
    defs: Defs<'_>,
    clip_rect: Option<LayoutRect>,
    svg_origin: &LayoutPoint,
    cropped: bool,
) -> (u64, u64) {
    let mut hasher = DualHasher::new();

    for element in bez.elements() {
        match element {
            PathEl::MoveTo(p) => {
                0u8.hash(&mut hasher);
                hash_kurbo_point(&mut hasher, &p);
            },
            PathEl::LineTo(p) => {
                1u8.hash(&mut hasher);
                hash_kurbo_point(&mut hasher, &p);
            },
            PathEl::QuadTo(p0, p1) => {
                2u8.hash(&mut hasher);
                hash_kurbo_point(&mut hasher, &p0);
                hash_kurbo_point(&mut hasher, &p1);
            },
            PathEl::CurveTo(p0, p1, p2) => {
                3u8.hash(&mut hasher);
                hash_kurbo_point(&mut hasher, &p0);
                hash_kurbo_point(&mut hasher, &p1);
                hash_kurbo_point(&mut hasher, &p2);
            },
            PathEl::ClosePath => 4u8.hash(&mut hasher),
        }
    }

    match fill {
        None => 0u8.hash(&mut hasher),
        Some(f) => {
            1u8.hash(&mut hasher);
            hash_paint_server(&mut hasher, f.paint_server.as_ref(), defs);
            f.opacity.get().to_bits().hash(&mut hasher);
            (f.fill_rule == FillRule::EvenOdd).hash(&mut hasher);
        },
    }

    match stroke {
        None => 0u8.hash(&mut hasher),
        Some(s) => {
            1u8.hash(&mut hasher);
            hash_paint_server(&mut hasher, s.paint_server.as_ref(), defs);
            s.opacity.get().to_bits().hash(&mut hasher);
            s.width.get().to_bits().hash(&mut hasher);
            match s.line_cap {
                LineCap::Butt => 0u8,
                LineCap::Round => 1,
                LineCap::Square => 2,
            }
            .hash(&mut hasher);
            match s.line_join {
                LineJoin::Miter => 0u8,
                LineJoin::MiterClip => 1,
                LineJoin::Round => 2,
                LineJoin::Bevel => 3,
                LineJoin::Arcs => 4,
            }
            .hash(&mut hasher);
            s.miter_limit.to_bits().hash(&mut hasher);
            match &s.dash_array {
                None => 0u8.hash(&mut hasher),
                Some(dashes) => {
                    1u8.hash(&mut hasher);
                    dashes.len().hash(&mut hasher);
                    for dash in dashes {
                        dash.to_bits().hash(&mut hasher);
                    }
                },
            }
            s.dash_offset.to_bits().hash(&mut hasher);
        },
    }

    node_opacity.to_bits().hash(&mut hasher);
    match path_length {
        None => 0u8.hash(&mut hasher),
        Some(length) => {
            1u8.hash(&mut hasher);
            length.to_bits().hash(&mut hasher);
        },
    }
    // Linear part only: translation is intentionally excluded so movement reuses the pixels (Phase 2).
    node_xform.m11.to_bits().hash(&mut hasher);
    node_xform.m12.to_bits().hash(&mut hasher);
    node_xform.m21.to_bits().hash(&mut hasher);
    node_xform.m22.to_bits().hash(&mut hasher);
    // A *cropped* pixmap depends on the viewport position, so the exact placement becomes part of the content: hash the clip rect, the document origin and ...
    if cropped {
        1u8.hash(&mut hasher);
        if let Some(clip) = clip_rect {
            clip.min.x.to_bits().hash(&mut hasher);
            clip.min.y.to_bits().hash(&mut hasher);
            clip.max.x.to_bits().hash(&mut hasher);
            clip.max.y.to_bits().hash(&mut hasher);
        }
        svg_origin.x.to_bits().hash(&mut hasher);
        svg_origin.y.to_bits().hash(&mut hasher);
        node_xform.m31.to_bits().hash(&mut hasher);
        node_xform.m32.to_bits().hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);
    }
    viewbox_scale.0.to_bits().hash(&mut hasher);
    viewbox_scale.1.to_bits().hash(&mut hasher);
    scale.to_bits().hash(&mut hasher);
    non_scaling_stroke.hash(&mut hasher);
    match shape_ci {
        ColorInterpolation::Auto => 0u8,
        ColorInterpolation::Srgb => 1,
        ColorInterpolation::LinearRGB => 2,
    }
    .hash(&mut hasher);

    (hasher.finish(), hasher.secondary())
}

fn hash_kurbo_point(hasher: &mut impl Hasher, point: &KurboPoint) {
    point.x.to_bits().hash(hasher);
    point.y.to_bits().hash(hasher);
}

/// Whether a paint server resolves to a pattern (which is not cacheable).
fn paint_uses_pattern(paint: &PaintServer, defs: Defs<'_>) -> bool {
    match paint {
        PaintServer::Pattern(_) => true,
        PaintServer::Ref { .. } => matches!(
            defs.resolve_paint_server(paint),
            Some(PaintServer::Pattern(_))
        ),
        _ => false,
    }
}

/// Hash a paint server structurally: colors and definitions by value, never via pointers or `Debug` formatting.
fn hash_paint_server(hasher: &mut impl Hasher, paint: Option<&PaintServer>, defs: Defs<'_>) {
    let Some(paint) = paint else {
        0u8.hash(hasher);
        return;
    };
    match paint {
        PaintServer::Solid(color) => {
            1u8.hash(hasher);
            hash_svg_color(hasher, color);
        },
        PaintServer::Gradient(gradient) => {
            2u8.hash(hasher);
            hash_gradient_def(hasher, gradient);
        },
        PaintServer::Pattern(pattern) => {
            3u8.hash(hasher);
            hash_pattern_def(hasher, pattern);
        },
        PaintServer::Ref { id, fallback } => {
            4u8.hash(hasher);
            id.as_str().hash(hasher);
            if let Some(color) = fallback {
                hash_svg_color(hasher, color);
            }
            match defs.resolve_paint_server(paint) {
                Some(PaintServer::Gradient(gradient)) => {
                    5u8.hash(hasher);
                    hash_gradient_def(hasher, &gradient);
                },
                Some(PaintServer::Pattern(pattern)) => {
                    6u8.hash(hasher);
                    hash_pattern_def(hasher, &pattern);
                },
                Some(PaintServer::Solid(color)) => {
                    7u8.hash(hasher);
                    hash_svg_color(hasher, &color);
                },
                Some(PaintServer::Ref { .. }) => 8u8.hash(hasher),
                Some(PaintServer::ContextFill) => 9u8.hash(hasher),
                Some(PaintServer::ContextStroke) => 10u8.hash(hasher),
                None => 11u8.hash(hasher),
            }
        },
        PaintServer::ContextFill => 12u8.hash(hasher),
        PaintServer::ContextStroke => 13u8.hash(hasher),
    }
}

fn hash_svg_color(hasher: &mut impl Hasher, color: &svgtypes::Color) {
    color.red.hash(hasher);
    color.green.hash(hasher);
    color.blue.hash(hasher);
    color.alpha.hash(hasher);
}

fn hash_gradient_length(hasher: &mut impl Hasher, length: GradientLength) {
    match length {
        GradientLength::Number(v) => {
            0u8.hash(hasher);
            v.to_bits().hash(hasher);
        },
        GradientLength::Percentage(v) => {
            1u8.hash(hasher);
            v.to_bits().hash(hasher);
        },
    }
}

fn hash_transform_ops(hasher: &mut impl Hasher, transforms: &[TransformOp]) {
    transforms.len().hash(hasher);
    for op in transforms {
        match op {
            TransformOp::Translate(x, y) => {
                0u8.hash(hasher);
                x.to_bits().hash(hasher);
                y.to_bits().hash(hasher);
            },
            TransformOp::Scale(x, y) => {
                1u8.hash(hasher);
                x.to_bits().hash(hasher);
                y.to_bits().hash(hasher);
            },
            TransformOp::Rotate(angle, cx, cy) => {
                2u8.hash(hasher);
                angle.to_bits().hash(hasher);
                cx.to_bits().hash(hasher);
                cy.to_bits().hash(hasher);
            },
            TransformOp::SkewX(angle) => {
                3u8.hash(hasher);
                angle.to_bits().hash(hasher);
            },
            TransformOp::SkewY(angle) => {
                4u8.hash(hasher);
                angle.to_bits().hash(hasher);
            },
            TransformOp::Matrix(m) => {
                5u8.hash(hasher);
                for value in m {
                    value.to_bits().hash(hasher);
                }
            },
        }
    }
}

fn hash_gradient_common(
    hasher: &mut impl Hasher,
    href: Option<&str>,
    units: GradientUnits,
    stops: &[crate::model::document::GradientStop],
    transform: &[TransformOp],
    spread_method: SpreadMethod,
    color_interpolation: ColorInterpolation,
    explicit: &crate::model::document::GradientExplicit,
) {
    href.hash(hasher);
    match units {
        GradientUnits::ObjectBoundingBox => 0u8.hash(hasher),
        GradientUnits::UserSpaceOnUse => 1u8.hash(hasher),
    }
    stops.len().hash(hasher);
    for stop in stops {
        stop.offset.to_bits().hash(hasher);
        hash_svg_color(hasher, &stop.color);
    }
    hash_transform_ops(hasher, transform);
    match spread_method {
        SpreadMethod::Pad => 0u8.hash(hasher),
        SpreadMethod::Reflect => 1u8.hash(hasher),
        SpreadMethod::Repeat => 2u8.hash(hasher),
    }
    match color_interpolation {
        ColorInterpolation::Auto => 0u8.hash(hasher),
        ColorInterpolation::Srgb => 1u8.hash(hasher),
        ColorInterpolation::LinearRGB => 2u8.hash(hasher),
    }
    explicit.x1.hash(hasher);
    explicit.y1.hash(hasher);
    explicit.x2.hash(hasher);
    explicit.y2.hash(hasher);
    explicit.cx.hash(hasher);
    explicit.cy.hash(hasher);
    explicit.r.hash(hasher);
    explicit.fx.hash(hasher);
    explicit.fy.hash(hasher);
    explicit.fr.hash(hasher);
    explicit.units.hash(hasher);
    explicit.spread_method.hash(hasher);
    explicit.transform.hash(hasher);
    explicit.stops.hash(hasher);
    explicit.color_interpolation.hash(hasher);
}

fn hash_gradient_def(hasher: &mut impl Hasher, gradient: &GradientDef) {
    match gradient {
        GradientDef::Linear(lg) => {
            0u8.hash(hasher);
            hash_gradient_length(hasher, lg.x1);
            hash_gradient_length(hasher, lg.y1);
            hash_gradient_length(hasher, lg.x2);
            hash_gradient_length(hasher, lg.y2);
            hash_gradient_common(
                hasher,
                lg.href.as_deref(),
                lg.units,
                &lg.stops,
                &lg.transform,
                lg.spread_method,
                lg.color_interpolation,
                &lg.explicit,
            );
        },
        GradientDef::Radial(rg) => {
            1u8.hash(hasher);
            hash_gradient_length(hasher, rg.cx);
            hash_gradient_length(hasher, rg.cy);
            hash_gradient_length(hasher, rg.r);
            hash_gradient_length(hasher, rg.fx);
            hash_gradient_length(hasher, rg.fy);
            hash_gradient_length(hasher, rg.fr);
            hash_gradient_common(
                hasher,
                rg.href.as_deref(),
                rg.units,
                &rg.stops,
                &rg.transform,
                rg.spread_method,
                rg.color_interpolation,
                &rg.explicit,
            );
        },
    }
}

fn hash_pattern_length(hasher: &mut impl Hasher, length: PatternLength) {
    match length {
        PatternLength::Number(v) => {
            0u8.hash(hasher);
            v.to_bits().hash(hasher);
        },
        PatternLength::Percentage(v) => {
            1u8.hash(hasher);
            v.to_bits().hash(hasher);
        },
    }
}

fn hash_pattern_def(hasher: &mut impl Hasher, pattern: &PatternDef) {
    // Pattern paints are not raster-cached (see `rasterize_bez`), so the tile `root`
    // subtree pixels never depend on this fingerprint; hash the global geometry/transform only.
    hash_pattern_length(hasher, pattern.width);
    hash_pattern_length(hasher, pattern.height);
    hash_pattern_length(hasher, pattern.x);
    hash_pattern_length(hasher, pattern.y);
    match pattern.pattern_units {
        PatternUnits::ObjectBoundingBox => 0u8.hash(hasher),
        PatternUnits::UserSpaceOnUse => 1u8.hash(hasher),
    }
    match pattern.pattern_content_units {
        PatternContentUnits::ObjectBoundingBox => 0u8.hash(hasher),
        PatternContentUnits::UserSpaceOnUse => 1u8.hash(hasher),
    }
    hash_transform_ops(hasher, &pattern.transform);
    match pattern.view_box {
        Some(vb) => {
            1u8.hash(hasher);
            vb.min_x.get().to_bits().hash(hasher);
            vb.min_y.get().to_bits().hash(hasher);
            vb.width.get().to_bits().hash(hasher);
            vb.height.get().to_bits().hash(hasher);
        },
        None => 0u8.hash(hasher),
    }
    match pattern.aspect_ratio {
        Some(ar) => {
            1u8.hash(hasher);
            match ar.align {
                AspectAlign::None => 0u8.hash(hasher),
                AspectAlign::XMinYMin => 1u8.hash(hasher),
                AspectAlign::XMidYMin => 2u8.hash(hasher),
                AspectAlign::XMaxYMin => 3u8.hash(hasher),
                AspectAlign::XMinYMid => 4u8.hash(hasher),
                AspectAlign::XMidYMid => 5u8.hash(hasher),
                AspectAlign::XMaxYMid => 6u8.hash(hasher),
                AspectAlign::XMinYMax => 7u8.hash(hasher),
                AspectAlign::XMidYMax => 8u8.hash(hasher),
                AspectAlign::XMaxYMax => 9u8.hash(hasher),
            }
            match ar.meet_or_slice {
                MeetOrSlice::Meet => 0u8.hash(hasher),
                MeetOrSlice::Slice => 1u8.hash(hasher),
            }
        },
        None => 0u8.hash(hasher),
    }
}

#[cfg(test)]
mod tests {
    use vello_cpu::kurbo::{Point, Rect};
    use vello_cpu::peniko::{GradientKind, RadialGradientPosition};

    use super::*;
    use crate::model::document::{GradientExplicit, GradientLength, RadialGradient};
    use crate::model::transform::TransformOp;

    /// A concentric `<radialGradient>` centered at (50%, 50%) with `r="30%"`.
    fn radial(units: GradientUnits, transform: Vec<TransformOp>) -> RadialGradient {
        RadialGradient {
            id: "g".into(),
            href: None,
            cx: GradientLength::Percentage(50.0),
            cy: GradientLength::Percentage(50.0),
            r: GradientLength::Percentage(30.0),
            fx: GradientLength::Percentage(50.0),
            fy: GradientLength::Percentage(50.0),
            fr: GradientLength::Number(0.0),
            units,
            stops: vec![],
            transform,
            spread_method: SpreadMethod::Reflect,
            color_interpolation: ColorInterpolation::Auto,
            explicit: GradientExplicit::default(),
        }
    }

    /// The radial position peniko recorded for `g`.
    fn radial_position(g: &Gradient) -> RadialGradientPosition {
        assert_eq!(g.extend, Extend::Reflect);
        let GradientKind::Radial(pos) = &g.kind else {
            panic!("expected a radial gradient");
        };
        *pos
    }

    /// Resolve `rg` against a 240x80 box at the origin, without a viewBox scale, into its radial position and paint transform.
    fn resolve(
        rg: &RadialGradient,
    ) -> Option<(RadialGradientPosition, Option<vello_cpu::kurbo::Affine>)> {
        let bbox = Rect::new(0.0, 0.0, 240.0, 80.0);
        let (g, paint_transform) =
            radial_to_peniko(rg, 240.0, 80.0, (1.0, 1.0), &bbox, ColorInterpolation::Srgb)?;
        Some((radial_position(&g), paint_transform))
    }

    fn assert_point_approx(got: Point, want: (f64, f64)) {
        assert!(
            (got.x - want.0).abs() < 1e-4 && (got.y - want.1).abs() < 1e-4,
            "point {got:?} != {want:?}"
        );
    }

    /// Without a `gradientTransform` the gradient lives in pixmap-local space: the ellipse of a 240x80 box is a 72px circle squeezed by 1/3 in `y`.
    #[test]
    fn radial_without_transform_stays_in_pixmap_space() {
        let (pos, paint_transform) =
            resolve(&radial(GradientUnits::ObjectBoundingBox, vec![])).expect("gradient paints");
        assert_point_approx(pos.start_center, (120.0, 40.0));
        assert_point_approx(pos.end_center, (120.0, 40.0));
        assert!(pos.start_radius == 0.0 && (pos.end_radius - 72.0).abs() < 1e-4);
        let squeeze = paint_transform.expect("ellipse carries a paint transform");
        assert_point_approx(squeeze * Point::new(120.0, 112.0), (120.0, 64.0));
        assert_point_approx(squeeze * Point::new(192.0, 40.0), (192.0, 40.0));
    }

    /// `gradientTransform` is applied before the bounding-box scale: with `scale(0.5)` the unit square maps onto the first quarter of a 240x80 box, so the ...
    #[test]
    fn radial_object_bbox_transform_scales_gradient_space() {
        let rg = radial(
            GradientUnits::ObjectBoundingBox,
            vec![TransformOp::Scale(0.5, 0.5)],
        );
        let (pos, paint_transform) = resolve(&rg).expect("gradient paints");
        assert_point_approx(pos.start_center, (0.5, 0.5));
        assert_point_approx(pos.end_center, (0.5, 0.5));
        assert!(pos.start_radius == 0.0 && (pos.end_radius - 0.3).abs() < 1e-6);
        let placement = paint_transform.expect("transformed gradient carries a paint transform");
        assert_point_approx(placement * Point::new(0.5, 0.5), (60.0, 20.0));
        assert_point_approx(placement * Point::new(0.8, 0.5), (96.0, 20.0));
        assert_point_approx(placement * Point::new(0.5, 0.8), (60.0, 32.0));
    }

    /// A rotation turns the circle into a tilted ellipse that no circle-plus-axis-aligned scale could express; the circle itself is left untouched and only ...
    #[test]
    fn radial_object_bbox_rotation_only_rotates_placement() {
        let rg = radial(
            GradientUnits::ObjectBoundingBox,
            vec![TransformOp::Rotate(90.0, 0.0, 0.0)],
        );
        let (pos, paint_transform) = resolve(&rg).expect("gradient paints");
        assert_point_approx(pos.end_center, (0.5, 0.5));
        let placement = paint_transform.expect("transformed gradient carries a paint transform");
        assert_point_approx(placement * Point::new(0.5, 0.5), (-120.0, 40.0));
    }

    /// `userSpaceOnUse`: the gradient stays in user space and the placement applies the transform first, then the viewBox scale and bbox origin.
    #[test]
    fn radial_user_space_transform_precedes_viewbox_scale() {
        let mut rg = radial(
            GradientUnits::UserSpaceOnUse,
            vec![TransformOp::Translate(10.0, 20.0)],
        );
        rg.cx = GradientLength::Number(100.0);
        rg.cy = GradientLength::Number(50.0);
        rg.r = GradientLength::Number(20.0);
        rg.fx = GradientLength::Number(100.0);
        rg.fy = GradientLength::Number(50.0);
        let bbox = Rect::new(300.0, 400.0, 700.0, 480.0);
        let (g, paint_transform) = radial_to_peniko(
            &rg,
            400.0,
            80.0,
            (2.0, 2.0),
            &bbox,
            ColorInterpolation::Srgb,
        )
        .expect("gradient paints");
        let placement = paint_transform.expect("transformed gradient carries a paint transform");
        let pos = radial_position(&g);
        assert_point_approx(pos.end_center, (100.0, 50.0));
        assert!((pos.end_radius - 20.0).abs() < 1e-5);
        assert_point_approx(placement * Point::new(100.0, 50.0), (-80.0, -260.0));
    }

    /// A non-invertible `gradientTransform` has no gradient space to sample from and paints nothing.
    #[test]
    fn radial_non_invertible_transform_paints_nothing() {
        for transform in [
            vec![TransformOp::Scale(0.0, 1.0)],
            vec![TransformOp::Matrix([1.0, 0.0, 1.0, 0.0, 0.0, 0.0])],
        ] {
            let rg = radial(GradientUnits::ObjectBoundingBox, transform);
            assert!(resolve(&rg).is_none());
        }
    }
}


#[cfg(test)]
mod cache_key_tests {
    use super::*;
    use crate::model::document::{ClipPathDef, FilterDef, MarkerDef, MaskDef, PatternDef};
    use crate::model::geometry::{PathCommand, PathData, Point as ModelPoint};
    use crate::model::units::Opacity;
    use std::collections::HashMap;
    use std::sync::Arc;

    /// Owns empty definition maps so tests can build a `Defs<'_>` value.
    struct DefStore {
        gradients: HashMap<String, Arc<GradientDef>>,
        clip_paths: HashMap<String, Arc<ClipPathDef>>,
        patterns: HashMap<String, Arc<PatternDef>>,
        masks: HashMap<String, Arc<MaskDef>>,
        filters: HashMap<String, Arc<FilterDef>>,
        markers: HashMap<String, Arc<MarkerDef>>,
    }

    impl DefStore {
        fn new() -> Self {
            Self {
                gradients: HashMap::new(),
                clip_paths: HashMap::new(),
                patterns: HashMap::new(),
                masks: HashMap::new(),
                filters: HashMap::new(),
                markers: HashMap::new(),
            }
        }

        fn defs(&self) -> Defs<'_> {
            Defs {
                gradients: &self.gradients,
                clip_paths: &self.clip_paths,
                patterns: &self.patterns,
                masks: &self.masks,
                filters: &self.filters,
                markers: &self.markers,
            }
        }
    }

    fn test_bez() -> BezPath {
        path_data_to_bez(&PathData {
            commands: vec![
                PathCommand::MoveTo(ModelPoint::new(10.0, 10.0)),
                PathCommand::LineTo(ModelPoint::new(90.0, 10.0)),
                PathCommand::LineTo(ModelPoint::new(50.0, 90.0)),
                PathCommand::Close,
            ],
        })
    }

    fn solid_fill(red: u8) -> FillParams {
        FillParams {
            paint_server: Some(PaintServer::Solid(svgtypes::Color::new_rgb(red, 20, 30))),
            opacity: Opacity::ONE,
            fill_rule: FillRule::NonZero,
        }
    }

    fn solid_stroke(width: f32) -> StrokeParams {
        StrokeParams {
            paint_server: Some(PaintServer::Solid(svgtypes::Color::new_rgb(1, 2, 3))),
            opacity: Opacity::ONE,
            width: crate::model::units::Length::new(width),
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            miter_limit: 4.0,
            dash_array: None,
            dash_offset: 0.0,
        }
    }

    fn key(
        bez: &BezPath,
        fill: &FillParams,
        stroke: Option<&StrokeParams>,
        xform: Transform2D<f32, (), ()>,
        defs: Defs<'_>,
    ) -> u64 {
        raster_content_key(
            bez,
            Some(fill),
            stroke,
            1.0,
            (1.0, 1.0),
            1.0,
            xform,
            false,
            None,
            ColorInterpolation::Srgb,
            defs,
            None,
            &LayoutPoint::zero(),
            false,
        )
    }

    #[test]
    fn key_is_translation_invariant() {
        // Phase 2: moving a shape must not change the key (pixels are identical).
        let store = DefStore::new();
        let defs = store.defs();
        let bez = test_bez();
        let fill = solid_fill(10);
        let identity = Transform2D::<f32, (), ()>::identity();
        let moved = Transform2D::<f32, (), ()>::translation(42.0, -17.5);
        assert_eq!(
            key(&bez, &fill, None, identity, defs),
            key(&bez, &fill, None, moved, defs),
        );
    }

    #[test]
    fn key_changes_with_geometry() {
        let store = DefStore::new();
        let defs = store.defs();
        let fill = solid_fill(10);
        let identity = Transform2D::<f32, (), ()>::identity();
        let mut other = test_bez();
        other.elements_mut()[1] = PathEl::LineTo(KurboPoint::new(95.0, 10.0));
        assert_ne!(
            key(&test_bez(), &fill, None, identity, defs),
            key(&other, &fill, None, identity, defs),
        );
    }

    #[test]
    fn key_changes_with_fill() {
        let store = DefStore::new();
        let defs = store.defs();
        let bez = test_bez();
        let identity = Transform2D::<f32, (), ()>::identity();
        assert_ne!(
            key(&bez, &solid_fill(10), None, identity, defs),
            key(&bez, &solid_fill(11), None, identity, defs),
        );
    }

    #[test]
    fn key_changes_with_stroke_width() {
        let store = DefStore::new();
        let defs = store.defs();
        let bez = test_bez();
        let fill = solid_fill(10);
        let identity = Transform2D::<f32, (), ()>::identity();
        let thin = solid_stroke(1.0);
        let thick = solid_stroke(2.0);
        assert_ne!(
            key(&bez, &fill, Some(&thin), identity, defs),
            key(&bez, &fill, Some(&thick), identity, defs),
        );
    }

    #[test]
    fn key_changes_with_scale_and_rotation() {
        let store = DefStore::new();
        let defs = store.defs();
        let bez = test_bez();
        let fill = solid_fill(10);
        let identity = Transform2D::<f32, (), ()>::identity();
        let scaled = Transform2D::<f32, (), ()>::scale(2.0, 2.0);
        let rotated = Transform2D::<f32, (), ()>::new(0.8, 0.6, -0.6, 0.8, 0.0, 0.0);
        let base = key(&bez, &fill, None, identity, defs);
        assert_ne!(base, key(&bez, &fill, None, scaled, defs));
        assert_ne!(base, key(&bez, &fill, None, rotated, defs));
    }

    #[test]
    fn key_changes_with_opacity() {
        let store = DefStore::new();
        let defs = store.defs();
        let bez = test_bez();
        let fill = solid_fill(10);
        let identity = Transform2D::<f32, (), ()>::identity();
        let opaque = raster_content_key(
            &bez,
            Some(&fill),
            None,
            1.0,
            (1.0, 1.0),
            1.0,
            identity,
            false,
            None,
            ColorInterpolation::Srgb,
            defs,
            None,
            &LayoutPoint::zero(),
            false,
        );
        let translucent = raster_content_key(
            &bez,
            Some(&fill),
            None,
            0.5,
            (1.0, 1.0),
            1.0,
            identity,
            false,
            None,
            ColorInterpolation::Srgb,
            defs,
            None,
            &LayoutPoint::zero(),
            false,
        );
        assert_ne!(opaque, translucent);
    }

    #[test]
    fn cropped_key_is_position_sensitive_but_uncropped_is_not() {
        let store = DefStore::new();
        let defs = store.defs();
        let bez = test_bez();
        let fill = solid_fill(10);
        let clip = Some(LayoutRect::from_origin_and_size(
            LayoutPoint::new(0.0, 0.0),
            webrender_api::units::LayoutSize::new(200.0, 200.0),
        ));
        let origin = LayoutPoint::zero();
        let identity = Transform2D::<f32, (), ()>::identity();
        let moved = Transform2D::<f32, (), ()>::translation(50.0, 10.0);
        let key_for = |xform, cropped| {
            raster_content_key(
                &bez,
                Some(&fill),
                None,
                1.0,
                (1.0, 1.0),
                1.0,
                xform,
                false,
                None,
                ColorInterpolation::Srgb,
                defs,
                clip,
                &origin,
                cropped,
            )
        };
        assert_eq!(
            key_for(identity, false),
            key_for(moved, false),
            "uncropped rasters are translation invariant (movement reuse)",
        );
        assert_ne!(
            key_for(identity, true),
            key_for(moved, true),
            "cropped rasters pin the position",
        );
    }
}
