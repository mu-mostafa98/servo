/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Skia backend seam.
//!
//! This is the only module in `servo-svg` that imports `skia_safe`. The rest of
//! the renderer talks to Skia through the small set of functions exposed here
//! so the local binding can be replaced by the internal FFI + RAII layer later.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use euclid::Transform2D;
use kurbo::{Affine, BezPath, PathEl, Shape as _};
use skia_safe::gradient_shader::{interpolation, Interpolation};
use skia_safe::{
    AlphaType, ClipOp, Color, Color4f, ColorType, ImageInfo, Matrix, Paint, PaintCap, PaintJoin,
    PaintStyle, Path, PathFillType, Shader, Surface, TileMode,
};
use webrender_api::DisplayListBuilder;
use webrender_api::units::{LayoutPoint, LayoutRect};

use crate::model::document::{
    Defs, GradientDef, GradientUnits, LinearGradient, RadialGradient, SpreadMethod,
};
use crate::model::style::paint_servers::PaintServer;
use crate::model::style::{ColorInterpolation, FillParams, FillRule, LineCap, LineJoin, StrokeParams};
use crate::render::effects::mask::MaskRaster;
use crate::render::geometry::ComplexClip;
use crate::render::renderer::gradient::{
    normalized_diagonal, object_bbox_linear_endpoints, object_bbox_linear_fractions,
    stops_for_srgb_interpolation,
};
use crate::render::renderer::path::{
    RasterGeometry, raster_content_keys, raster_geometry, transform_to_affine,
};
use crate::render::renderer::transform;
use crate::{CachedRaster, RasterSink, RasterizedImage};

/// Convert a kurbo path into a Skia path.
pub(crate) fn bez_to_sk_path(bez: &BezPath, fill_type: PathFillType) -> Path {
    let mut path = Path::new();
    for element in bez.elements() {
        match *element {
            PathEl::MoveTo(p) => {
                path.move_to((p.x as f32, p.y as f32));
            },
            PathEl::LineTo(p) => {
                path.line_to((p.x as f32, p.y as f32));
            },
            PathEl::QuadTo(c, p) => {
                path.quad_to((c.x as f32, c.y as f32), (p.x as f32, p.y as f32));
            },
            PathEl::CurveTo(c1, c2, p) => {
                path.cubic_to(
                    (c1.x as f32, c1.y as f32),
                    (c2.x as f32, c2.y as f32),
                    (p.x as f32, p.y as f32),
                );
            },
            PathEl::ClosePath => {
                path.close();
            },
        }
    }
    path.set_fill_type(fill_type);
    path
}

fn fill_type(rule: FillRule) -> PathFillType {
    match rule {
        FillRule::NonZero => PathFillType::Winding,
        FillRule::EvenOdd => PathFillType::EvenOdd,
    }
}

enum PaintSource {
    None,
    Solid(Color),
    Gradient(Arc<GradientDef>, f32),
}

fn resolve_paint(
    paint_server: &Option<PaintServer>,
    opacity: f32,
    defs: Defs<'_>,
) -> Result<PaintSource, ()> {
    let Some(server) = paint_server else {
        return Ok(PaintSource::None);
    };
    match defs.resolve_paint_server(server) {
        Some(PaintServer::Solid(c)) => {
            let a = (c.alpha as f32 * opacity).round().clamp(0.0, 255.0) as u8;
            Ok(PaintSource::Solid(Color::from_argb(
                a, c.red, c.green, c.blue,
            )))
        },
        Some(PaintServer::Gradient(def)) => Ok(PaintSource::Gradient(def, opacity)),
        // Pattern fills are handled by the native WebRender path before we get
        // here; treat one as unsupported so the caller can fall back safely.
        Some(PaintServer::Pattern(_)) => Err(()),
        Some(PaintServer::Ref { .. }) |
        Some(PaintServer::ContextFill) |
        Some(PaintServer::ContextStroke) |
        None => Ok(PaintSource::None),
    }
}

fn tile_mode(spread: SpreadMethod) -> TileMode {
    match spread {
        SpreadMethod::Pad => TileMode::Clamp,
        SpreadMethod::Reflect => TileMode::Mirror,
        SpreadMethod::Repeat => TileMode::Repeat,
    }
}

fn gradient_interpolation() -> Interpolation {
    Interpolation {
        in_premul: interpolation::InPremul::No,
        color_space: interpolation::ColorSpace::Destination,
        hue_method: interpolation::HueMethod::Shorter,
    }
}

fn affine_matrix(affine: Affine) -> Matrix {
    let c = affine.as_coeffs();
    Matrix::new_all(
        c[0] as f32,
        c[2] as f32,
        c[4] as f32,
        c[1] as f32,
        c[3] as f32,
        c[5] as f32,
        0.0,
        0.0,
        1.0,
    )
}

fn linear_shader(
    lg: &LinearGradient,
    colors: &[Color4f],
    positions: &[f32],
    mode: TileMode,
    css_w: f32,
    css_h: f32,
    viewbox_scale: (f32, f32),
    bbox: &kurbo::Rect,
    scale: f32,
) -> Option<Shader> {
    let (x1, y1, x2, y2) = match lg.units {
        GradientUnits::ObjectBoundingBox => {
            let (fx1, fy1, fx2, fy2) = object_bbox_linear_fractions(lg);
            object_bbox_linear_endpoints(fx1, fy1, fx2, fy2, 0.0, 0.0, css_w, css_h)
        },
        GradientUnits::UserSpaceOnUse => (
            lg.x1.to_user_space(css_w) * viewbox_scale.0 - bbox.x0 as f32,
            lg.y1.to_user_space(css_h) * viewbox_scale.1 - bbox.y0 as f32,
            lg.x2.to_user_space(css_w) * viewbox_scale.0 - bbox.x0 as f32,
            lg.y2.to_user_space(css_h) * viewbox_scale.1 - bbox.y0 as f32,
        ),
    };
    Shader::linear_gradient_with_interpolation(
        ((x1 * scale, y1 * scale), (x2 * scale, y2 * scale)),
        (colors, None),
        Some(positions),
        mode,
        gradient_interpolation(),
        None,
    )
}

fn radial_shader(
    rg: &RadialGradient,
    colors: &[Color4f],
    positions: &[f32],
    mode: TileMode,
    css_w: f32,
    css_h: f32,
    viewbox_scale: (f32, f32),
    bbox: &kurbo::Rect,
    scale: f32,
) -> Option<Shader> {
    // Returns (center, radius, focal, focal_radius, local_matrix_in_css_space).
    let (center, radius, focal, focal_radius, placement) = if !rg.transform.is_empty() {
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
                Affine::scale_non_uniform(css_w as f64, css_h as f64) * gradient_transform,
            ),
            GradientUnits::UserSpaceOnUse => {
                let nd = normalized_diagonal(css_w, css_h);
                (
                    (
                        rg.cx.to_user_space(css_w),
                        rg.cy.to_user_space(css_h),
                        rg.r.to_user_space(nd),
                    ),
                    (
                        rg.fx.to_user_space(css_w),
                        rg.fy.to_user_space(css_h),
                        rg.fr.to_user_space(nd),
                    ),
                    Affine::translate((-bbox.x0, -bbox.y0)) *
                        Affine::scale_non_uniform(viewbox_scale.0 as f64, viewbox_scale.1 as f64) *
                        gradient_transform,
                )
            },
        };
        if !placement.is_finite() || placement.determinant() == 0.0 {
            return None;
        }
        (
            (cx, cy),
            r,
            (fx, fy),
            fr.max(0.0),
            Some(placement),
        )
    } else {
        let (cx, cy, rx, ry, fx, fy, fr) = match rg.units {
            GradientUnits::ObjectBoundingBox => (
                rg.cx.to_object_bbox() * css_w,
                rg.cy.to_object_bbox() * css_h,
                rg.r.to_object_bbox() * css_w,
                rg.r.to_object_bbox() * css_h,
                rg.fx.to_object_bbox() * css_w,
                rg.fy.to_object_bbox() * css_h,
                rg.fr.to_object_bbox() * css_w,
            ),
            GradientUnits::UserSpaceOnUse => {
                let nd = normalized_diagonal(css_w, css_h);
                let r = rg.r.to_user_space(nd) * viewbox_scale.0;
                (
                    rg.cx.to_user_space(css_w) * viewbox_scale.0 - bbox.x0 as f32,
                    rg.cy.to_user_space(css_h) * viewbox_scale.1 - bbox.y0 as f32,
                    r,
                    r,
                    rg.fx.to_user_space(css_w) * viewbox_scale.0 - bbox.x0 as f32,
                    rg.fy.to_user_space(css_h) * viewbox_scale.1 - bbox.y0 as f32,
                    rg.fr.to_user_space(nd) * viewbox_scale.0,
                )
            },
        };
        let is_ellipse = rx > 0.0 && ry > 0.0 && (rx - ry).abs() > f32::EPSILON;
        let paint_transform = if is_ellipse {
            let k = (ry / rx) as f64;
            Some(
                Affine::translate((cx as f64, cy as f64)) *
                    Affine::scale_non_uniform(1.0, k) *
                    Affine::translate((-cx as f64, -cy as f64)),
            )
        } else {
            None
        };
        let focal_y = if is_ellipse {
            cy + (fy - cy) * (rx / ry)
        } else {
            fy
        };
        ((cx, cy), rx, (fx, focal_y), fr.max(0.0), paint_transform)
    };

    let local_matrix = {
        let mut m = Matrix::scale((scale, scale));
        if let Some(placement) = placement {
            m.post_concat(&affine_matrix(placement));
        }
        m
    };
    Shader::two_point_conical_gradient_with_interpolation(
        ((focal.0, focal.1), focal_radius),
        ((center.0, center.1), radius),
        (colors, None),
        Some(positions),
        mode,
        gradient_interpolation(),
        Some(&local_matrix),
    )
}

fn make_paint(
    source: &PaintSource,
    css_w: f32,
    css_h: f32,
    viewbox_scale: (f32, f32),
    bbox: &kurbo::Rect,
    scale: f32,
    shape_ci: ColorInterpolation,
) -> Result<Option<Paint>, ()> {
    let mut paint = Paint::default();
    paint.set_anti_alias(true);
    match source {
        PaintSource::None => return Ok(None),
        PaintSource::Solid(color) => {
            paint.set_color(*color);
        },
        PaintSource::Gradient(def, opacity) => {
            let ci = match def.color_interpolation() {
                ColorInterpolation::Auto => shape_ci,
                other => other,
            };
            let stops = stops_for_srgb_interpolation(def.stops(), ci);
            if stops.is_empty() {
                return Ok(None);
            }
            let colors: Vec<Color4f> = stops
                .iter()
                .map(|(_, c)| Color4f::new(c.r, c.g, c.b, c.a * *opacity))
                .collect();
            let positions: Vec<f32> = stops.iter().map(|(offset, _)| *offset).collect();
            let mode = tile_mode(def.spread_method());
            let shader = match def.as_ref() {
                GradientDef::Linear(lg) => linear_shader(
                    lg,
                    &colors,
                    &positions,
                    mode,
                    css_w,
                    css_h,
                    viewbox_scale,
                    bbox,
                    scale,
                ),
                GradientDef::Radial(rg) => radial_shader(
                    rg,
                    &colors,
                    &positions,
                    mode,
                    css_w,
                    css_h,
                    viewbox_scale,
                    bbox,
                    scale,
                ),
            };
            let Some(shader) = shader else {
                return Err(());
            };
            paint.set_shader(shader);
        },
    }
    Ok(Some(paint))
}

fn cap(cap: LineCap) -> PaintCap {
    match cap {
        LineCap::Butt => PaintCap::Butt,
        LineCap::Round => PaintCap::Round,
        LineCap::Square => PaintCap::Square,
    }
}

fn join(join: LineJoin) -> PaintJoin {
    match join {
        LineJoin::Miter | LineJoin::MiterClip => PaintJoin::Miter,
        LineJoin::Round | LineJoin::Arcs => PaintJoin::Round,
        LineJoin::Bevel => PaintJoin::Bevel,
    }
}

fn clip_to_sk_path(
    clip: &ComplexClip,
    viewbox_scale: (f32, f32),
    scale: f32,
    translate_x: f64,
    translate_y: f64,
) -> Path {
    let mut path = clip.path.clone();
    path.apply_affine(Affine::scale_non_uniform(
        viewbox_scale.0 as f64,
        viewbox_scale.1 as f64,
    ));
    path.apply_affine(Affine::scale(scale as f64));
    path.apply_affine(Affine::translate((translate_x, translate_y)));
    bez_to_sk_path(&path, fill_type(clip.fill_rule))
}

fn dash_effect(
    stroke: &StrokeParams,
    bez: &BezPath,
    stroke_scale: f32,
    path_length: Option<f32>,
) -> Option<skia_safe::PathEffect> {
    let dashes = stroke.dash_array.as_ref()?;
    let calibration = match path_length {
        Some(pl) if pl > 0.0 && pl.is_finite() => {
            (bez.perimeter(0.1) / pl as f64).max(1e-6)
        },
        _ => 1.0,
    };
    let dash_scale = stroke_scale as f64 * calibration;
    let intervals: Vec<f32> = dashes
        .iter()
        .map(|d| (*d as f64 * dash_scale) as f32)
        .collect();
    let phase = (stroke.dash_offset as f64 * dash_scale) as f32;
    skia_safe::dash_path_effect::new(&intervals, phase)
}

/// Rasterize a path/polygon/polyline with Skia.
///
/// Returns `false` when this shape needs a paint the Skia layer does not
/// implement yet (gradients). The caller then uses the existing vello path.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rasterize_path_skia(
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
    alpha_mask: Option<&MaskRaster>,
    path_length: Option<f32>,
    defs: Defs<'_>,
    shape_ci: ColorInterpolation,
    subpixel_origin: bool,
) -> bool {
    let fill_source = match fill {
        Some(fill) => match resolve_paint(
            &fill.paint_server,
            fill.opacity.get() * node_opacity,
            defs,
        ) {
            Ok(source) => source,
            Err(()) => return false,
        },
        None => PaintSource::None,
    };
    let stroke_source = match stroke {
        Some(stroke) => match resolve_paint(
            &stroke.paint_server,
            stroke.opacity.get() * node_opacity,
            defs,
        ) {
            Ok(source) => source,
            Err(()) => return false,
        },
        None => PaintSource::None,
    };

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
        return true;
    };

    let cacheable = sink.raster_cache.is_some() &&
        complex_clips.is_empty() &&
        alpha_mask.is_none() &&
        !subpixel_origin;
    let cache_keys = cacheable.then(|| {
        let (base_key, base_check) = raster_content_keys(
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
        );
        let mut hasher = crate::random_hasher();
        "skia-path".hash(&mut hasher);
        base_key.hash(&mut hasher);
        base_check.hash(&mut hasher);
        let key = hasher.finish();
        let mut check_hasher = crate::random_hasher();
        "skia-path-check".hash(&mut check_hasher);
        base_check.hash(&mut check_hasher);
        base_key.hash(&mut check_hasher);
        let key_check = check_hasher.finish();
        (key, key_check)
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
        return true;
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

    let mut bez_local = bez_scaled;
    bez_local.apply_affine(Affine::scale(scale as f64));
    bez_local.apply_affine(Affine::translate((translate_x, translate_y)));

    let fill_rule = fill.map(|f| f.fill_rule).unwrap_or(FillRule::NonZero);
    let path = bez_to_sk_path(&bez_local, fill_type(fill_rule));

    let clips: Vec<Path> = complex_clips
        .iter()
        .map(|clip| clip_to_sk_path(clip, viewbox_scale, scale, translate_x, translate_y))
        .collect();

    let fill_paint = match make_paint(
        &fill_source,
        css_w,
        css_h,
        viewbox_scale,
        &bbox,
        scale,
        shape_ci,
    ) {
        Ok(paint) => paint,
        Err(()) => return false,
    };
    let stroke_paint = match make_paint(
        &stroke_source,
        css_w,
        css_h,
        viewbox_scale,
        &bbox,
        scale,
        shape_ci,
    ) {
        Ok(paint) => paint,
        Err(()) => return false,
    };

    let info = ImageInfo::new(
        (i32::from(w), i32::from(h)),
        ColorType::RGBA8888,
        AlphaType::Premul,
        None,
    );
    let Some(mut surface) = Surface::new_raster(&info, None, None) else {
        return false;
    };
    {
        let canvas = surface.canvas();
        canvas.clear(Color::TRANSPARENT);
        for clip in &clips {
            canvas.clip_path(clip, ClipOp::Intersect, true);
        }

        if let Some(mut paint) = fill_paint {
            paint.set_style(PaintStyle::Fill);
            canvas.draw_path(&path, &paint);
        }

        if let (Some(mut paint), Some(stroke)) = (stroke_paint, stroke) {
            paint.set_style(PaintStyle::Stroke);
            paint.set_stroke_width(stroke.width.get() * stroke_scale);
            paint.set_stroke_cap(cap(stroke.line_cap));
            paint.set_stroke_join(join(stroke.line_join));
            paint.set_stroke_miter(stroke.miter_limit.max(1.0));
            if let Some(effect) = dash_effect(stroke, bez, stroke_scale, path_length) {
                paint.set_path_effect(effect);
            }
            canvas.draw_path(&path, &paint);
        }
    }

    let info = surface.image_info();
    let row_bytes = info.min_row_bytes();
    let mut rgba = vec![0u8; row_bytes * h as usize];
    if !surface.read_pixels(&info, &mut rgba, row_bytes, (0, 0)) {
        return false;
    }
    let width_px = w as usize;
    if row_bytes != width_px * 4 {
        let height_px = h as usize;
        let mut tight = vec![0u8; width_px * height_px * 4];
        for row in 0..height_px {
            let src = &rgba[row * row_bytes..row * row_bytes + width_px * 4];
            tight[row * width_px * 4..(row + 1) * width_px * 4].copy_from_slice(src);
        }
        rgba = tight;
    }

    let mut raster_x = svg_origin.x + origin_x as f32;
    let mut raster_y = svg_origin.y + origin_y as f32;
    let mut raster_w = w as u32;
    let mut raster_h = h as u32;

    if cropped && let Some(clip) = clip_rect {
        let css_w = raster_w as f32 / scale;
        let css_h = raster_h as f32 / scale;
        let cx0 = raster_x.max(clip.min.x);
        let cy0 = raster_y.max(clip.min.y);
        let cx1 = (raster_x + css_w).min(clip.max.x);
        let cy1 = (raster_y + css_h).min(clip.max.y);
        if cx0 >= cx1 || cy0 >= cy1 {
            return true;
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
                rgba[idx] = (rgba[idx] as f32 * mask_alpha).round() as u8;
                rgba[idx + 1] = (rgba[idx + 1] as f32 * mask_alpha).round() as u8;
                rgba[idx + 2] = (rgba[idx + 2] as f32 * mask_alpha).round() as u8;
                rgba[idx + 3] = (rgba[idx + 3] as f32 * mask_alpha).round() as u8;
            }
        }
    }

    let hash = crate::hash_pixel_bytes(&rgba);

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
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skia_path_draws() {
        let mut surface = skia_safe::Surface::new_raster_n32_premul((100, 100)).unwrap();
        surface.canvas().clear(Color::TRANSPARENT);
        let mut bez = BezPath::new();
        bez.move_to((10.0, 10.0));
        bez.line_to((90.0, 10.0));
        bez.line_to((50.0, 90.0));
        bez.close_path();
        let path = bez_to_sk_path(&bez, PathFillType::Winding);
        assert!(!path.is_empty());
        let mut paint = Paint::default();
        paint.set_anti_alias(true);
        paint.set_color(Color::RED);
        surface.canvas().draw_path(&path, &paint);
        let info = surface.image_info();
        let row_bytes = info.min_row_bytes();
        let mut pixels = vec![0u8; row_bytes * 100];
        assert!(surface.read_pixels(&info, &mut pixels, row_bytes, (0, 0)));
        assert!(pixels.iter().any(|b| *b != 0));
    }

    #[test]
    fn skia_radial_gradient_draws() {
        use crate::model::document::{
            GradientExplicit, GradientLength, GradientStop, RadialGradient,
        };

        let rg = RadialGradient {
            id: "g".into(),
            href: None,
            cx: GradientLength::Percentage(50.0),
            cy: GradientLength::Percentage(50.0),
            r: GradientLength::Percentage(50.0),
            fx: GradientLength::Percentage(50.0),
            fy: GradientLength::Percentage(50.0),
            fr: GradientLength::Number(0.0),
            units: GradientUnits::ObjectBoundingBox,
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: svgtypes::Color::new_rgb(255, 0, 0),
                },
                GradientStop {
                    offset: 1.0,
                    color: svgtypes::Color::new_rgb(0, 0, 255),
                },
            ],
            transform: vec![],
            spread_method: SpreadMethod::Pad,
            color_interpolation: ColorInterpolation::Srgb,
            explicit: GradientExplicit::default(),
        };
        let source = PaintSource::Gradient(Arc::new(GradientDef::Radial(rg)), 1.0);
        let bbox = kurbo::Rect::new(0.0, 0.0, 100.0, 100.0);
        let paint = make_paint(
            &source,
            100.0,
            100.0,
            (1.0, 1.0),
            &bbox,
            1.0,
            ColorInterpolation::Srgb,
        )
        .unwrap()
        .unwrap();
        let info = ImageInfo::new(
            (100, 100),
            ColorType::RGBA8888,
            AlphaType::Premul,
            None,
        );
        let mut surface = Surface::new_raster(&info, None, None).unwrap();
        surface.canvas().clear(Color::TRANSPARENT);
        surface
            .canvas()
            .draw_rect(skia_safe::Rect::from_xywh(0.0, 0.0, 100.0, 100.0), &paint);
        let info = surface.image_info();
        let row_bytes = info.min_row_bytes();
        let mut pixels = vec![0u8; row_bytes * 100];
        assert!(surface.read_pixels(&info, &mut pixels, row_bytes, (0, 0)));
        let center_at = 50 * row_bytes + 50 * 4;
        let corner_at = 2 * row_bytes + 2 * 4;
        let center = &pixels[center_at..center_at + 4];
        let corner = &pixels[corner_at..corner_at + 4];
        assert!(center[0] > center[2], "center should be red: {center:?}");
        assert!(corner[2] > corner[0], "corner should be blue: {corner:?}");
    }

    #[test]
    fn skia_radial_ellipse_gradient_draws() {
        use crate::model::document::{
            GradientExplicit, GradientLength, GradientStop, RadialGradient,
        };

        let rg = RadialGradient {
            id: "g".into(),
            href: None,
            cx: GradientLength::Percentage(50.0),
            cy: GradientLength::Percentage(50.0),
            r: GradientLength::Percentage(50.0),
            fx: GradientLength::Percentage(50.0),
            fy: GradientLength::Percentage(50.0),
            fr: GradientLength::Number(0.0),
            units: GradientUnits::ObjectBoundingBox,
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: svgtypes::Color::new_rgb(255, 0, 0),
                },
                GradientStop {
                    offset: 1.0,
                    color: svgtypes::Color::new_rgb(0, 0, 255),
                },
            ],
            transform: vec![],
            spread_method: SpreadMethod::Pad,
            color_interpolation: ColorInterpolation::Srgb,
            explicit: GradientExplicit::default(),
        };
        let source = PaintSource::Gradient(Arc::new(GradientDef::Radial(rg)), 1.0);
        let bbox = kurbo::Rect::new(0.0, 0.0, 200.0, 100.0);
        let paint = make_paint(
            &source,
            200.0,
            100.0,
            (1.0, 1.0),
            &bbox,
            1.0,
            ColorInterpolation::Srgb,
        )
        .unwrap()
        .unwrap();
        let info = ImageInfo::new(
            (200, 100),
            ColorType::RGBA8888,
            AlphaType::Premul,
            None,
        );
        let mut surface = Surface::new_raster(&info, None, None).unwrap();
        surface.canvas().clear(Color::TRANSPARENT);
        surface
            .canvas()
            .draw_rect(skia_safe::Rect::from_xywh(0.0, 0.0, 200.0, 100.0), &paint);
        let info = surface.image_info();
        let row_bytes = info.min_row_bytes();
        let mut pixels = vec![0u8; row_bytes * 100];
        assert!(surface.read_pixels(&info, &mut pixels, row_bytes, (0, 0)));
        let at = |x: usize, y: usize| {
            let i = y * row_bytes + x * 4;
            [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
        };
        let center = at(100, 50);
        let right = at(199, 50);
        let bottom = at(100, 99);
        assert!(center[0] > center[2], "center should be red: {center:?}");
        assert!(right[2] > right[0], "right edge should be blue: {right:?}");
        assert!(bottom[2] > bottom[0], "bottom edge should be blue: {bottom:?}");
    }

    #[test]
    fn skia_linear_gradient_draws() {
        use crate::model::document::{
            GradientExplicit, GradientLength, GradientStop, LinearGradient,
        };

        let lg = LinearGradient {
            id: "g".into(),
            href: None,
            x1: GradientLength::Number(0.0),
            y1: GradientLength::Number(0.0),
            x2: GradientLength::Number(1.0),
            y2: GradientLength::Number(0.0),
            units: GradientUnits::ObjectBoundingBox,
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: svgtypes::Color::new_rgb(255, 0, 0),
                },
                GradientStop {
                    offset: 1.0,
                    color: svgtypes::Color::new_rgb(0, 0, 255),
                },
            ],
            transform: vec![],
            spread_method: SpreadMethod::Pad,
            color_interpolation: ColorInterpolation::Srgb,
            explicit: GradientExplicit::default(),
        };
        let source = PaintSource::Gradient(Arc::new(GradientDef::Linear(lg)), 1.0);
        let bbox = kurbo::Rect::new(0.0, 0.0, 100.0, 100.0);
        let paint = make_paint(
            &source,
            100.0,
            100.0,
            (1.0, 1.0),
            &bbox,
            1.0,
            ColorInterpolation::Srgb,
        )
        .unwrap()
        .unwrap();
        let info = ImageInfo::new(
            (100, 100),
            ColorType::RGBA8888,
            AlphaType::Premul,
            None,
        );
        let mut surface = Surface::new_raster(&info, None, None).unwrap();
        surface.canvas().clear(Color::TRANSPARENT);
        surface
            .canvas()
            .draw_rect(skia_safe::Rect::from_xywh(0.0, 0.0, 100.0, 100.0), &paint);
        let info = surface.image_info();
        let row_bytes = info.min_row_bytes();
        let mut pixels = vec![0u8; row_bytes * 100];
        assert!(surface.read_pixels(&info, &mut pixels, row_bytes, (0, 0)));
        let left = &pixels[50 * row_bytes..50 * row_bytes + 4];
        let right = &pixels[50 * row_bytes + 99 * 4..50 * row_bytes + 100 * 4];
        assert!(left[0] > left[2], "left should be red-dominant: {left:?}");
        assert!(right[2] > right[0], "right should be blue-dominant: {right:?}");
    }
}
