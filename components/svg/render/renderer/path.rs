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

use crate::model::document::{Defs, GradientDef, GradientUnits, SpreadMethod};
use crate::model::element::shape::Path;
use crate::model::style::paint_servers::PaintServer;
use crate::model::style::{ColorInterpolation, FillParams, FillRule, LineCap, LineJoin, StrokeParams};
use crate::render::geometry::{ComplexClip, path_data_to_bez};
use crate::render::renderer::{
    Render, RenderContext, color_interpolation, fill_rule, non_scaling_stroke, transform,
};
use crate::{CachedRaster, RasterSink, RasterizationJob, RasterizedImage};

/// Maximum pixmap size (in device pixels) for a cacheable uncropped raster.
///
/// Larger shapes keep the viewport-clipped pixmap (whose cache key pins the
/// position, because cropping depends on placement) so off-screen geometry
/// cannot size an enormous pixmap.
const MAX_UNCROPPED_RASTER_PIXELS: f64 = 4_194_304.0; // 2048 x 2048

/// Tolerance for flattening bezier curves into line segments.
/// Lower values = smoother curves, more segments.
/// 0.1 px is invisible to the user at any reasonable zoom level.
const FLATTEN_TOLERANCE: f64 = 0.1;

/// A resolved paint for rasterization — either a solid color or a gradient.
pub(crate) enum ResolvedPaint {
    Solid(AlphaColor<Srgb>),
    /// A gradient plus an optional paint transform.  Radial gradients in
    /// `objectBoundingBox` units become elliptical under a non-uniform bounding
    /// box (§13.2.2), but peniko's `Gradient` models only circular radii — the
    /// ellipse is encoded as a circle plus a non-uniform paint transform (see
    /// [`radial_to_peniko`]).  A radial gradient with a `gradientTransform` is
    /// likewise a circle in its own coordinate space plus the paint transform
    /// that places it (see [`transformed_radial_to_peniko`]).
    Gradient(Gradient, Option<vello_cpu::kurbo::Affine>),
}

/// Renders an SVG `<path>` via vello_cpu (solid or gradient, preserving curves).
impl Render for Path {
    fn render(&self, ctx: &mut RenderContext) {
        // Round-trip the model path back into kurbo space for the native/bez
        // pipeline.
        let bez = path_data_to_bez(&self.path);

        if ctx.native_rendering {
            // Pattern content: render natively so reference frames apply.
            // Stroke each subpath independently (no connecting segments);
            // fill only closed paths.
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

        // CPU-rasterized shapes bypass reference frames, so fold the nested
        // viewBox translation into the raster position explicitly.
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

/// Map an SVG [`LineJoin`] to kurbo's [`Join`]. `miter-clip` and `arcs` have no
/// direct kurbo equivalent; approximate them as miter and round respectively.
pub(crate) fn line_join_to_kurbo(join: LineJoin) -> vello_cpu::kurbo::Join {
    match join {
        LineJoin::Miter | LineJoin::MiterClip => vello_cpu::kurbo::Join::Miter,
        LineJoin::Round | LineJoin::Arcs => vello_cpu::kurbo::Join::Round,
        LineJoin::Bevel => vello_cpu::kurbo::Join::Bevel,
    }
}

/// Convert an euclid `Transform2D` to a kurbo `Affine`.
pub(crate) fn transform_to_affine(xform: &Transform2D<f32, (), ()>) -> vello_cpu::kurbo::Affine {
    // euclid (column-vector):  x' = m11·x + m21·y + m31, y' = m12·x + m22·y + m32
    // kurbo Affine (augmented): | a c e |   x' = a·x + c·y + e
    //                           | b d f |   y' = b·x + d·y + f
    vello_cpu::kurbo::Affine::new([
        xform.m11 as f64,
        xform.m12 as f64,
        xform.m21 as f64,
        xform.m22 as f64,
        xform.m31 as f64,
        xform.m32 as f64,
    ])
}

/// Rasterize a `BezPath` (solid fill/stroke or gradient) via vello_cpu into a
/// [`RasterizedImage`], uploaded and pushed inline through `sink`.
///
/// `shape_ci` is the referencing shape's effective `color-interpolation`
/// (resolved to `Srgb`/`LinearRGB`); a gradient's own authored value still
/// takes precedence over it.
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

    // Phase 1 raster cache: identical shape content is rasterized once. The
    // key excludes translation (Phase 2), so moving a shape without changing
    // its geometry, paint or scale reuses the pixels too. Sub-viewport
    // clipping crops the pixmap by position, and masks/complex clips alter the
    // pixels, so those bypass the cache.
    let cacheable = sink.raster_cache.is_some() &&
        complex_clips.is_empty() &&
        alpha_mask.is_none() &&
        !subpixel_origin;
    let cache_key = cacheable.then(|| {
        raster_content_key(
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
    if let (Some(cache), Some(key)) = (sink.raster_cache, cache_key) &&
        let Some(cached) = cache.get(key) &&
        cached.width == u32::from(geometry.width) &&
        cached.height == u32::from(geometry.height) &&
        cached.scale == scale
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
            },
        );
        return;
    }

    // Phase 3: offload rasterization when the cache supports it. This frame
    // skips the shape; the worker stores the pixels and asks for a new
    // rendering update, whose rebuild of the display list hits the cache.
    if sink.allow_async && let (Some(cache), Some(key)) = (sink.raster_cache, cache_key) {
        let owned_defs = OwnedDefs::from_defs(defs);
        let job_fill = fill.cloned();
        let job_stroke = stroke.cloned();
        let job_bez = bez.clone();
        let job_bez_scaled = bez_scaled.clone();
        let job_geometry = geometry.clone();
        let job_origin = *svg_origin;
        let job_clip_rect = clip_rect;
        let job = RasterizationJob {
            key,
            run: Box::new(move || {
                let defs = owned_defs.defs();
                let raster = render_raster_with_geometry(
                    &job_bez,
                    job_bez_scaled,
                    job_geometry,
                    job_fill.as_ref(),
                    job_stroke.as_ref(),
                    node_opacity,
                    &job_origin,
                    viewbox_scale,
                    scale,
                    job_clip_rect,
                    &[],
                    None,
                    path_length,
                    defs,
                    shape_ci,
                )?;
                Some(std::sync::Arc::new(CachedRaster {
                    width: raster.width,
                    height: raster.height,
                    scale: raster.scale,
                    content_hash: raster.content_hash,
                    data: raster.data,
                }))
            }),
        };
        if cache.submit(job) {
            return;
        }
    }

    let Some(raster) = render_raster_with_geometry(
        bez,
        bez_scaled,
        geometry,
        fill,
        stroke,
        node_opacity,
        svg_origin,
        viewbox_scale,
        scale,
        clip_rect,
        complex_clips,
        alpha_mask,
        path_length,
        defs,
        shape_ci,
    ) else {
        return;
    };
    if let (Some(cache), Some(key)) = (sink.raster_cache, cache_key) {
        cache.put(
            key,
            std::sync::Arc::new(CachedRaster {
                width: raster.width,
                height: raster.height,
                scale: raster.scale,
                content_hash: raster.content_hash,
                data: std::sync::Arc::clone(&raster.data),
            }),
        );
    }
    sink.emit(wr, raster);
}

/// Rasterize a shape into pixels, without touching the display list.
///
/// This is the pure core shared by the synchronous path and asynchronous
/// workers (Phase 3): it resolves paints, rasterizes with vello_cpu, crops and
/// masks, and returns the finished image.
#[allow(clippy::too_many_arguments)]
fn render_raster_with_geometry(
    bez: &BezPath,
    bez_scaled: BezPath,
    geometry: RasterGeometry,
    fill: Option<&FillParams>,
    stroke: Option<&StrokeParams>,
    node_opacity: f32,
    svg_origin: &LayoutPoint,
    viewbox_scale: (f32, f32),
    scale: f32,
    clip_rect: Option<LayoutRect>,
    complex_clips: &[ComplexClip],
    alpha_mask: Option<&crate::render::effects::mask::MaskRaster>,
    path_length: Option<f32>,
    defs: Defs<'_>,
    shape_ci: ColorInterpolation,
) -> Option<RasterizedImage> {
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

    // Scale to device resolution, then offset the path so it sits inside the
    // device-resolution pixmap.
    let mut bez_local = bez_scaled;
    bez_local.apply_affine(vello_cpu::kurbo::Affine::scale_non_uniform(
        scale as f64,
        scale as f64,
    ));
    bez_local.apply_affine(vello_cpu::kurbo::Affine::translate((
        translate_x,
        translate_y,
    )));

    // Apply polygon/path clip-paths (and complex mask shapes) as vello clip
    // paths. Their geometry is already translated by `cur_origin` (the node's
    // translation-only origin), which matches `node_xform`'s translation for
    // translate-only transforms. They still need the viewBox scale, the device
    // scale, and the bbox translation to land in pixmap space — the same
    // transforms applied to `bez_local` after `node_xform`.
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
            // Dash lengths/offset are in user units, so scale them by the
            // same factor as the path (viewBox scale × node-transform scale
            // × device scale) before handing them to kurbo, which implements
            // SVG's odd-length-doubling rule.
            if let Some(dashes) = &s.dash_array {
                // SVG 2 `pathLength`: calibrate dash lengths/offset by the ratio
                // of the actual path length to the author-specified length, so
                // the dash pattern spans the path as the author intended
                // regardless of the real geometry.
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

    // Position and size of the raster in the target space (the space of
    // `svg_origin`), before any sub-viewport clip is applied. `x`/`y` are in
    // layout space; `width`/`height` are device pixels.
    let mut raster_x = svg_origin.x + origin_x as f32;
    let mut raster_y = svg_origin.y + origin_y as f32;
    let mut raster_w = w as u32;
    let mut raster_h = h as u32;

    // Clip the raster to the sub-viewport rect (when present), cropping the
    // pixmap data and repositioning it so only the visible part remains. The
    // clip rect lives in the same layout space as `svg_origin`, so pixel
    // offsets are scaled by the device factor.
    if cropped && let Some(clip) = clip_rect {
        let css_w = raster_w as f32 / scale;
        let css_h = raster_h as f32 / scale;
        let cx0 = raster_x.max(clip.min.x);
        let cy0 = raster_y.max(clip.min.y);
        let cx1 = (raster_x + css_w).min(clip.max.x);
        let cy1 = (raster_y + css_h).min(clip.max.y);
        if cx0 >= cx1 || cy0 >= cy1 {
            return None; // fully outside the clip — nothing to draw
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

    // Multiply the content's alpha by a rasterized luminance/alpha mask. The
    // mask raster lives in the same layout space as `svg_origin`, so each
    // content pixel is mapped through the shared layout coordinate system into
    // the mask's device-resolution pixmap. Pixels outside the mask's bounding
    // region are fully hidden (alpha 0).
    if let Some(mask) = alpha_mask {
        let mask_w = mask.width as usize;
        for row in 0..raster_h {
            for col in 0..raster_w {
                let idx = ((row * raster_w + col) * 4) as usize;
                let lx = raster_x + (col as f32 + 0.5) / scale;
                let ly = raster_y + (row as f32 + 0.5) / scale;
                let mx = (lx - mask.x) * mask.scale;
                let my = (ly - mask.y) * mask.scale;
                let mask_alpha: f32 = if mx < 0.0 ||
                    my < 0.0 ||
                    mx >= mask.width as f32 ||
                    my >= mask.height as f32
                {
                    0.0
                } else {
                    let mxi = mx as usize;
                    let myi = my as usize;
                    mask.data[((myi * mask_w + mxi) * 4) + 3] as f32 / 255.0
                };
                // `rgba` is premultiplied (vello_cpu produces premultiplied
                // pixels, and the raster is uploaded as PremultipliedAlpha), so
                // scaling the mask into the alpha must scale RGB by the same
                // factor to keep the unpremultiplied color unchanged.
                rgba[idx + 0] = (rgba[idx + 0] as f32 * mask_alpha).round() as u8;
                rgba[idx + 1] = (rgba[idx + 1] as f32 * mask_alpha).round() as u8;
                rgba[idx + 2] = (rgba[idx + 2] as f32 * mask_alpha).round() as u8;
                rgba[idx + 3] = (rgba[idx + 3] as f32 * mask_alpha).round() as u8;
            }
        }
    }

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    rgba.hash(&mut hasher);
    let hash = hasher.finish();

    Some(RasterizedImage {
        x: raster_x,
        y: raster_y,
        width: raster_w,
        height: raster_h,
        scale,
        data: std::sync::Arc::new(rgba),
        content_hash: hash,
    })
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
        // The paint transform lives in the same space as the gradient geometry,
        // so it must scale to device space too.  Conjugating a scale-around-a-
        // center transform by a uniform scale scales its center while leaving the
        // (non-uniform) scale factor unchanged.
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

/// Shared paint-server resolution for fill and stroke, which differ only in
/// their per-paint opacity.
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
    // Bind any `url(#id)` reference to a definition now, at render time.
    let resolved = paint_server.as_ref().and_then(|p| defs.resolve_paint_server(p));
    match &resolved {
        Some(PaintServer::Gradient(def)) => {
            let (mut gradient, transform) =
                gradient_def_to_peniko(def.as_ref(), w, h, viewbox_scale, bbox, shape_ci)?;
            // Gradients carry their alpha in the stop colors, so `fill-opacity`/
            // `stroke-opacity`/`opacity` must be folded in by scaling every
            // stop's premultiplied components (mirrors the solid-paint branch).
            scale_gradient_opacity(&mut gradient, paint_opacity * node_opacity);
            Some(ResolvedPaint::Gradient(gradient, transform))
        },
        Some(PaintServer::Solid(color)) => Some(ResolvedPaint::Solid(vello_color(
            color,
            paint_opacity * node_opacity,
        ))),
        // Pattern content is tiled by the native renderer; `context-fill`/
        // `context-stroke` and broken references rasterize as no paint.
        Some(PaintServer::Pattern(_)) |
        Some(PaintServer::Ref { .. }) |
        Some(PaintServer::ContextFill) |
        Some(PaintServer::ContextStroke) |
        None => None,
    }
}

/// Convert a [`GradientDef`] to a [`Gradient`] for rasterization.  `None`
/// means the gradient paints nothing (non-invertible `gradientTransform`).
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
            // Project in the normalized object-bounding-box space (Chrome's
            // behavior): non-uniform bbox scaling does not preserve perpendicular
            // projection, so projecting in the raw scaled box skews diagonals.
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
    // SVG gradients interpolate stop colors in *unpremultiplied* (straight)
    // alpha space, unlike CSS `linear-gradient()` which premultiplies. With
    // premultiplied interpolation a `white@1 → black@0` ramp fades a constant
    // white, but SVG (and Chrome/Skia) fades through gray, so the stop color
    // itself darkens as the alpha falls. This is the "transparent == transparent
    // black" behavior documented for SVG `stop-color`.
    g.interpolation_alpha_space = InterpolationAlphaSpace::Unpremultiplied;
    g
}

/// Convert a radial gradient to a [`Gradient`]: in pixmap-local coordinates,
/// or — when it carries a `gradientTransform` — in its own coordinate space
/// plus the paint transform that places it (see [`transformed_radial_to_peniko`]).
///
/// Returns `None` when the gradient paints nothing (a non-invertible
/// `gradientTransform`).
fn radial_to_peniko(
    rg: &crate::model::document::RadialGradient,
    w: f32,
    h: f32,
    viewbox_scale: (f32, f32),
    bbox: &kurbo::Rect,
    shape_ci: ColorInterpolation,
) -> Option<(Gradient, Option<vello_cpu::kurbo::Affine>)> {
    // `gradientTransform` is a general affine: under it the gradient circle can
    // become a rotated ellipse, which the circle-plus-axis-aligned-scale
    // encoding below cannot express.  Transformed gradients therefore stay in
    // their own coordinate space instead.
    if !rg.transform.is_empty() {
        return transformed_radial_to_peniko(rg, w, h, viewbox_scale, bbox, shape_ci);
    }

    // Resolve the center, focal point, outer radii, and focal radius into the
    // pixmap-local (bbox-relative) space.  For `objectBoundingBox` units the
    // outer radius resolves against *both* bbox dimensions (§13.2.2): a
    // non-square bounding box turns the conceptually-circular gradient into an
    // ellipse.  `userSpaceOnUse` is uniform, so its gradient is a circle.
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

    // peniko's `Gradient` models only circular radii, so an ellipse (rx != ry) is
    // expressed as a circle of radius `rx` plus a paint transform that scales `y`
    // by `ry / rx` about the center.  The gradient — including its focal point —
    // is evaluated in that circle space, so the focal point is pre-transformed
    // into it as well.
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
///
/// The geometry stays in the gradient's own coordinate space — the unit
/// bounding-box square for `objectBoundingBox`, user space for
/// `userSpaceOnUse` — where it is still a circle, and the paint transform
/// carries the whole placement: `gradientTransform` first, then the
/// bounding-box scale, or the viewBox scale and the bbox origin.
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
    // A non-invertible placement leaves no gradient space to sample from; as in
    // Chrome, such a gradient paints nothing.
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

/// Build the peniko [`Gradient`] whose radial geometry — focal point, focal
/// radius, center and outer radius — is given in the space the gradient is
/// evaluated in, with `paint_transform` mapping that space to the pixmap.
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
    // Same as `linear_to_peniko`: SVG radial gradients interpolate stop colors
    // in unpremultiplied (straight) alpha space, matching Chrome/Skia.
    g.interpolation_alpha_space = InterpolationAlphaSpace::Unpremultiplied;
    (g, paint_transform)
}

/// The effective color-interpolation of a gradient: the gradient's own authored
/// value wins; `auto` defers to the referencing shape's value (`shape_ci`).
fn resolve_gradient_ci(gradient_ci: ColorInterpolation, shape_ci: ColorInterpolation) -> ColorInterpolation {
    match gradient_ci {
        ColorInterpolation::Auto => shape_ci,
        other => other,
    }
}

/// Map an SVG [`ColorInterpolation`] to peniko's interpolation color space.
///
/// `Auto` and `Srgb` both interpolate in sRGB; `LinearRGB` uses linear-light
/// interpolation (`ColorSpaceTag::LinearSrgb`).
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
///
/// Stop colors are stored as [`DynamicColor`] with *unpremultiplied* (straight)
/// RGB components and separate alpha (the fourth component). Fading a gradient
/// must scale only the alpha, keeping the unpremultiplied stop color unchanged —
/// mirroring the solid-paint branch, which scales only alpha. Scaling all four
/// components would also darken the color (e.g. white → gray).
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

/// Flatten a `BezPath` into a list of subpaths (each a sequence of points),
/// preserving the `MoveTo` subpath boundaries so the native renderer can
/// stroke each subpath independently (no connecting segments).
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

// ======================= Tests =======================



/// Owned clone of the definition maps, used to move rasterization inputs to a
/// worker thread (`Defs` itself only holds references into the SVG tree).
struct OwnedDefs {
    gradients: std::collections::HashMap<String, std::sync::Arc<GradientDef>>,
    clip_paths:
        std::collections::HashMap<String, std::sync::Arc<crate::model::document::ClipPathDef>>,
    patterns:
        std::collections::HashMap<String, std::sync::Arc<crate::model::document::PatternDef>>,
    masks: std::collections::HashMap<String, std::sync::Arc<crate::model::document::MaskDef>>,
    filters:
        std::collections::HashMap<String, std::sync::Arc<crate::model::document::FilterDef>>,
    markers:
        std::collections::HashMap<String, std::sync::Arc<crate::model::document::MarkerDef>>,
}

impl OwnedDefs {
    fn from_defs(defs: Defs<'_>) -> Self {
        Self {
            gradients: defs.gradients.clone(),
            clip_paths: defs.clip_paths.clone(),
            patterns: defs.patterns.clone(),
            masks: defs.masks.clone(),
            filters: defs.filters.clone(),
            markers: defs.markers.clone(),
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

/// Raster placement/size for a shape, shared by rasterization and the cache-hit
/// path (which must not rasterize but still needs the pixmap's position).
#[derive(Clone)]
struct RasterGeometry {
    origin_x: f64,
    origin_y: f64,
    width: u16,
    height: u16,
    css_w: f32,
    css_h: f32,
    bbox: kurbo::Rect,
    stroke_scale: f32,
    /// Whether the pixmap was clamped to the sub-viewport. Uncropped rasters
    /// are position-independent, so moving the shape reuses them (Phase 2).
    cropped: bool,
}

/// Compute the transformed path plus its raster placement and size.
///
/// This is the geometry half of [`rasterize_bez`]; the cache-hit path calls it
/// to position the cached pixels at the shape's current location without
/// touching vello_cpu.
#[allow(clippy::too_many_arguments)]
fn raster_geometry(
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
    // Approximate scalar scale of the accumulated node transform, used to keep
    // stroke widths/dashes proportional. `sqrt(|det|)` is exact for uniform
    // scale and a reasonable approximation for skew/rotation.
    let node_scale = (node_xform.m11 * node_xform.m22 - node_xform.m12 * node_xform.m21)
        .abs()
        .sqrt()
        .max(1e-4);
    // CSS-space scale (viewBox × node transform), used for the stroke inset
    // that expands the layout-space bounding box.
    let css_scale = viewbox_scale.0 * node_scale;
    // Device-space scale (CSS scale × device pixel ratio), used for the stroke
    // width/dash lengths at raster time.
    let total_scale = css_scale * scale;
    let stroke_scale = if non_scaling_stroke {
        scale
    } else {
        total_scale
    };
    // The stroke's width in the CSS space `bez_scaled` lives in: used to expand
    // the pixmap bounds to include the (centered) stroke overhang.
    let stroke_css_scale = stroke_scale / scale;

    // Apply the node transform (full affine: translate/scale/rotate/skew), then
    // the viewBox scale so the pixmap is rasterized at viewport resolution.
    let mut bez_scaled = bez.clone();
    bez_scaled.apply_affine(transform_to_affine(&node_xform));
    bez_scaled.apply_affine(vello_cpu::kurbo::Affine::scale_non_uniform(
        viewbox_scale.0 as f64,
        viewbox_scale.1 as f64,
    ));

    let mut bbox = bez_scaled.bounding_box();
    // Expand the pixmap to include the stroke, which is centered on the path
    // outline and would otherwise be clipped at the fill's bounding box.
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
    // Clamp the raster bounds to the visible sub-viewport so off-screen
    // geometry (huge coordinates / stroke widths) can't size an enormous
    // pixmap.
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
        // Prefer the *uncropped* geometry when it is small enough: its pixels
        // no longer depend on the viewport position, so moving the shape reuses
        // the cached raster (Phase 2). WebRender clips the image item to the
        // fragment clip rect, so the visible result is unchanged. Oversized
        // geometry keeps the viewport-clipped pixmap so it cannot size an
        // enormous pixmap.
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
///
/// Deliberately excludes the translation part of `node_xform` (and the document
/// origin), so moving a shape without changing its geometry, paint or scale
/// reuses the cached pixels (Phase 2). Everything that changes the pixels —
/// path geometry, resolved paint, stroke parameters, opacity, scales and the
/// transform's linear part — is hashed.
#[allow(clippy::too_many_arguments)]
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
    let mut hasher = std::collections::hash_map::DefaultHasher::new();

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
    // Linear part only: translation is intentionally excluded so movement
    // reuses the pixels (Phase 2).
    node_xform.m11.to_bits().hash(&mut hasher);
    node_xform.m12.to_bits().hash(&mut hasher);
    node_xform.m21.to_bits().hash(&mut hasher);
    node_xform.m22.to_bits().hash(&mut hasher);
    // A *cropped* pixmap depends on the viewport position, so the exact
    // placement becomes part of the content: hash the clip rect, the document
    // origin and the translation. Uncropped (and unclipped) shapes keep the
    // translation-free key, so moving them reuses the cached pixels (Phase 2).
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

    hasher.finish()
}

fn hash_kurbo_point(hasher: &mut impl Hasher, point: &KurboPoint) {
    point.x.to_bits().hash(hasher);
    point.y.to_bits().hash(hasher);
}

/// Hash a paint server's identity: colors by value, gradient/pattern
/// definitions by their `Arc` identity (definitions are rebuilt when changed,
/// which allocates a new `Arc`), and references by their resolved definition.
fn hash_paint_server(hasher: &mut impl Hasher, paint: Option<&PaintServer>, defs: Defs<'_>) {
    let Some(paint) = paint else {
        0u8.hash(hasher);
        return;
    };
    match paint {
        PaintServer::Solid(color) => {
            1u8.hash(hasher);
            color.red.hash(hasher);
            color.green.hash(hasher);
            color.blue.hash(hasher);
            color.alpha.hash(hasher);
        },
        PaintServer::Gradient(gradient) => {
            2u8.hash(hasher);
            (std::sync::Arc::as_ptr(gradient) as usize).hash(hasher);
        },
        PaintServer::Pattern(pattern) => {
            3u8.hash(hasher);
            (std::sync::Arc::as_ptr(pattern) as usize).hash(hasher);
        },
        PaintServer::Ref { id, fallback } => {
            4u8.hash(hasher);
            id.as_str().hash(hasher);
            if let Some(color) = fallback {
                color.red.hash(hasher);
                color.green.hash(hasher);
                color.blue.hash(hasher);
                color.alpha.hash(hasher);
            }
            match defs.resolve_paint_server(paint) {
                Some(PaintServer::Gradient(gradient)) => {
                    5u8.hash(hasher);
                    (std::sync::Arc::as_ptr(&gradient) as usize).hash(hasher);
                },
                Some(PaintServer::Pattern(pattern)) => {
                    6u8.hash(hasher);
                    (std::sync::Arc::as_ptr(&pattern) as usize).hash(hasher);
                },
                Some(PaintServer::Solid(color)) => {
                    7u8.hash(hasher);
                    color.red.hash(hasher);
                    color.green.hash(hasher);
                    color.blue.hash(hasher);
                    color.alpha.hash(hasher);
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

    /// Resolve `rg` against a 240x80 box at the origin, without a viewBox
    /// scale, into its radial position and paint transform.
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

    /// Without a `gradientTransform` the gradient lives in pixmap-local space:
    /// the ellipse of a 240x80 box is a 72px circle squeezed by 1/3 in `y`.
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

    /// `gradientTransform` is applied before the bounding-box scale: with
    /// `scale(0.5)` the unit square maps onto the first quarter of a 240x80
    /// box, so the circle stays at (0.5, 0.5) r=0.3 in gradient space while the
    /// paint transform scales it by (120, 40).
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

    /// A rotation turns the circle into a tilted ellipse that no
    /// circle-plus-axis-aligned scale could express; the circle itself is left
    /// untouched and only the placement is rotated.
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

    /// `userSpaceOnUse`: the gradient stays in user space and the placement
    /// applies the transform first, then the viewBox scale and bbox origin.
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
        // (100, 50) → +10,+20 → ×2 → −(300, 400)
        assert_point_approx(placement * Point::new(100.0, 50.0), (-80.0, -260.0));
    }

    /// A non-invertible `gradientTransform` has no gradient space to sample
    /// from and paints nothing.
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
