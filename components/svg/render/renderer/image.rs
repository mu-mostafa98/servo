/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG `<image>` element renderer.
//!
//! When the layout layer has resolved the `href` to a WebRender [`ImageKey`]
//! (image already loaded), the image is drawn with `push_image`. The rendered
//! rect is computed by applying `preserveAspectRatio` (default `xMidYMid meet`)
//! to fit the image's natural dimensions within the viewport — avoiding
//! distortion. A failed load is handled by the layout layer, which substitutes
//! the shared broken-image icon (rippy.png); this renderer then draws that icon
//! plus a 1px inset border, matching the HTML `<img>` broken-image treatment.
//! A still-pending image (key not yet resolved) draws nothing until a reflow
//! re-resolves the key once the image loads.

use webrender_api::units::{LayoutPoint, LayoutRect, LayoutSideOffsets, LayoutSize};
use webrender_api::{
    AlphaType, BorderDetails, BorderRadius, BorderSide, BorderStyle, ColorF, CommonItemProperties,
    FilterOp, ImageRendering, MixBlendMode, NormalBorder, PrimitiveFlags, PropertyBinding,
    RasterSpace, SpaceAndClipInfo, StackingContextFlags, TransformStyle,
};

use crate::model::element::image::SvgImage;
use crate::render::renderer::{Render, RenderContext, clip_chain_option};
use crate::render::to_wr_image_key;
use crate::render::traversal::compute_viewbox_transform;

impl Render for SvgImage {
    fn render(&self, ctx: &mut RenderContext) {
        let x = ctx.svg_origin.x + self.x;
        let y = ctx.svg_origin.y + self.y;
        let vp_w = self.width;
        let vp_h = self.height;

        // Element-/group-level opacity. `push_image` has no opacity parameter,
        // so wrap the image in a stacking context carrying an opacity filter
        // (the same way CSS `opacity` is expressed natively).
        let opacity = ctx.style.opacity.get();
        let pushed_opacity = if opacity < 1.0 {
            let opacity_filter =
                FilterOp::Opacity(PropertyBinding::Value(opacity), opacity);
            ctx.wr.push_stacking_context(
                ctx.spatial_id,
                PrimitiveFlags::default(),
                clip_chain_option(ctx.clip_chain_id),
                TransformStyle::Flat,
                MixBlendMode::Normal,
                &[opacity_filter],
                &[],
                RasterSpace::Screen,
                StackingContextFlags::empty(),
                None,
            );
            true
        } else {
            false
        };

        let bounds = if let (Some(nw), Some(nh)) = (self.natural_width, self.natural_height) {
            // Apply preserveAspectRatio: fit the image's natural size into the
            // viewport rect (x, y, vp_w, vp_h) according to the alignment/slice.
            let (sx, sy, ox, oy) = compute_viewbox_transform(
                nw as f32,
                nh as f32,
                vp_w,
                vp_h,
                Some(&self.preserve_aspect_ratio),
            );
            LayoutRect::from_origin_and_size(
                LayoutPoint::new(x + ox, y + oy),
                LayoutSize::new(nw as f32 * sx, nh as f32 * sy),
            )
        } else {
            // No natural dimensions (pending / vector / missing metadata) —
            // fall back to filling the full viewport rect.
            LayoutRect::from_origin_and_size(LayoutPoint::new(x, y), LayoutSize::new(vp_w, vp_h))
        };

        let common = CommonItemProperties::new(
            bounds,
            SpaceAndClipInfo {
                spatial_id: ctx.spatial_id,
                clip_chain_id: ctx.clip_chain_id,
            },
        );

        if let Some(image_key) = self.image_key {
            // Image is loaded (or the shared broken-image icon was substituted) —
            // draw the raster image, filling the fitted rect.
            let key = to_wr_image_key(image_key);
            ctx.wr.push_image(
                &common,
                bounds,
                ImageRendering::Auto,
                AlphaType::PremultipliedAlpha,
                key,
                ColorF::WHITE,
            );
        }

        // A failed load draws the same 1px inset border as a broken HTML <img>.
        if self.broken_image {
            let viewport = LayoutRect::from_origin_and_size(
                LayoutPoint::new(x, y),
                LayoutSize::new(vp_w, vp_h),
            );
            let border_side = BorderSide {
                color: ColorF::BLACK,
                style: BorderStyle::Inset,
            };
            let border_common = CommonItemProperties::new(
                viewport,
                SpaceAndClipInfo {
                    spatial_id: ctx.spatial_id,
                    clip_chain_id: ctx.clip_chain_id,
                },
            );
            ctx.wr.push_border(
                &border_common,
                viewport,
                LayoutSideOffsets::new_all_same(1.0),
                BorderDetails::Normal(NormalBorder {
                    left: border_side,
                    right: border_side,
                    top: border_side,
                    bottom: border_side,
                    radius: BorderRadius::zero(),
                    do_aa: true,
                }),
            );
        }

        if pushed_opacity {
            ctx.wr.pop_stacking_context();
        }
    }
}
