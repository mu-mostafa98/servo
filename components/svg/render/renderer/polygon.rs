/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Rendering for SVG `<polygon>`.

use euclid::Transform2D;
use kurbo::Point as KurboPoint;
use webrender_api::units::LayoutPoint;

use crate::model::element::shape::Polygon;
use crate::render::renderer::path::rasterize_bez;
use crate::render::renderer::polyline::points_to_bez;
use crate::render::renderer::{Render, RenderContext, color_interpolation, non_scaling_stroke};

/// Renders an SVG `<polygon>` as a closed path.
///
/// - Default: vello_cpu rasterization.
/// - `native_rendering` (pattern content): WebRender primitives.
impl Render for Polygon {
    fn render(&self, ctx: &mut RenderContext) {
        // Model points are f32; the native/bez pipeline works in kurbo f64.
        let points: Vec<KurboPoint> = self
            .points
            .iter()
            .map(|p| KurboPoint::new(p.x as f64, p.y as f64))
            .collect();

        if points.len() < 2 {
            return;
        }

        if ctx.native_rendering {
            // Close the point list and delegate to Polyline's native path.
            let mut closed_points = points.clone();
            if let Some(first) = points.first() {
                closed_points.push(*first);
            }
            crate::render::renderer::polyline::render_native_polyline(&closed_points, ctx, true);
            return;
        }

        // A two-point polygon is a degenerate closed shape (zero area): its fill
        // is nothing and its stroke is just the segment between the two points.
        // Keeping it closed makes kurbo's stroke of the zero-area outline draw
        // nothing, so treat it as an open path (like a `<polyline>`) so the
        // stroke renders the segment — matching Chrome.
        let bez = points_to_bez(&points, points.len() > 2);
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
