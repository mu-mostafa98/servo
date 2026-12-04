/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Software SVG render engine for Servo.
//!
//! Converts an `SvgTree` (built from DOM in `layout::svg`) into WebRender
//! display list commands via [`render_svg_tree`].
//!
//! # Architecture
//!
//! The crate is split into two halves:
//!
//! * [`model`] — the pure SVG data model (elements, style, document, units), with no
//!   dependency on WebRender or the renderer.
//! * `render` — the rendering half (traversal, per-shape `Render` impls,
//!   effects), which consumes the model and emits display-list commands.
//!
//! | Module | Role |
//! |--------|------|
//! | [`model::element`] | SVG element types (shapes, image, text, nodes) |
//! | [`model::style`] | SVG property data types (fill, stroke, paint servers, node effects, …) |
//! | [`model::document`] | `SvgTree` document, viewport, and definition types (gradients, patterns, …) |
//! | [`model::error`] | Error types for SVG parsing failures |
//! | `render::traversal` | Recursive tree walk that produces the display list |
//! | `render::renderer` | Per-shape `Render` trait impls + fill/stroke/gradient pipelines |
//! | `render::tessellator` | Polygon triangulation + scanline rasterization |
//! | `render::effects` | Clip-path, mask, and filter resolution |
//!
//! The entry point is [`render_svg_tree`]; tree construction happens in the
//! `layout` crate's `svg` module (via `build_svg_tree`).

pub mod model;
mod render;

pub use model::element::SvgTag;
pub use model::element::image::SvgImage;
pub use model::element::text::{DominantBaseline, ShapedGlyph, TextAnchor, TextSpan};
pub use model::{document, element, error, geometry, resource, style, transform, units};
pub use render::renderer::gradient::color_at_t_with_space;
pub use render::hit_test::hit_test_svg_tree;
pub use render::traversal::render_svg_tree;
use webrender_api::units::{LayoutPoint, LayoutRect, LayoutSize};
use webrender_api::{
    AlphaType, ClipChainId, ColorF, CommonItemProperties, DisplayListBuilder, ExtendMode,
    GradientStop, ImageKey, ImageRendering, PrimitiveFlags, SpatialId,
};

/// A CPU-rasterized image (e.g. from vello_cpu path rendering) ready to be
/// uploaded to WebRender and pushed as a single image display item.
#[derive(Debug, Clone)]
pub struct RasterizedImage {
    /// X position in layout space.
    pub x: f32,
    /// Y position in layout space.
    pub y: f32,
    /// Width of the pixel data, in device pixels.
    pub width: u32,
    /// Height of the pixel data, in device pixels.
    pub height: u32,
    /// Device scale factor used to rasterize the image (device pixel ratio).
    /// The on-screen size in layout space is `width / scale × height / scale`.
    pub scale: f32,
    /// RGBA pixel data. Shared with the raster cache, so a cache hit re-uses
    /// the same allocation instead of copying the pixels.
    pub data: std::sync::Arc<Vec<u8>>,
    /// Content hash used to key the image cache.
    pub content_hash: u64,
}

/// A rasterized shape stored in the layout-thread raster cache.
///
/// Keyed by the engine's content fingerprint (see
/// `render::renderer::path::raster_content_key`): essentially the shape's
/// geometry, paint and style. The key deliberately excludes translation, so
/// moving a shape without changing its content reuses these pixels (Phase 2).
pub struct CachedRaster {
    /// Width of the pixel data, in device pixels.
    pub width: u32,
    /// Height of the pixel data, in device pixels.
    pub height: u32,
    /// Device scale used to rasterize the pixels.
    pub scale: f32,
    /// Content hash of the pixels (image-cache dedupe key).
    pub content_hash: u64,
    /// RGBA pixel data, shared with the image-cache upload.
    pub data: std::sync::Arc<Vec<u8>>,
}

/// Cache of CPU-rasterized shape pixels, keyed by the engine's content
/// fingerprint. Implemented by the layout layer with a bounded LRU.
pub trait RasterCache {
    /// Look up cached pixels for `key`, if present.
    fn get(&self, key: u64) -> Option<std::sync::Arc<CachedRaster>>;

    /// Store pixels for `key`.
    fn put(&self, key: u64, raster: std::sync::Arc<CachedRaster>);

    /// Try to rasterize `job` asynchronously (Phase 3).
    ///
    /// Returns `true` when the job was accepted, or was already in flight — the
    /// caller should skip drawing the shape in the current frame; the result is
    /// stored in the cache and a rendering update is requested when it is
    /// ready. Returns `false` when asynchronous rendering is unavailable and
    /// the caller should rasterize inline.
    fn submit(&self, job: RasterizationJob) -> bool {
        let _ = job;
        false
    }
}

/// A rasterization job that can run on a worker thread and store its result in
/// the [`RasterCache`].
pub struct RasterizationJob {
    /// Cache key the produced pixels are stored under.
    pub key: u64,
    /// Renders the pixels off-thread. Returns `None` when nothing was produced.
    pub run: Box<dyn FnOnce() -> Option<std::sync::Arc<CachedRaster>> + Send + 'static>,
}

/// A native WebRender gradient, fully resolved to absolute layout coordinates
/// and ready to be pushed via `create_gradient`/`create_radial_gradient` +
/// `push_gradient`/`push_radial_gradient`.
#[derive(Debug, Clone)]
pub enum GradientKind {
    Linear {
        start: LayoutPoint,
        end: LayoutPoint,
        stops: Vec<GradientStop>,
        extend_mode: ExtendMode,
    },
    Radial {
        center: LayoutPoint,
        radius: LayoutSize,
        stops: Vec<GradientStop>,
        extend_mode: ExtendMode,
    },
}

/// Uploads CPU-rasterized RGBA pixels into the WebRender image cache and
/// returns the resulting [`ImageKey`].
///
/// Kept minimal (a single method) so [`crate`] does not depend on `net_traits`;
/// the layout layer adapts its `ImageCache` to this trait.
pub trait RasterImageUploader {
    /// Upload raw RGBA pixels keyed by `hash`; return the image key, or `None`
    /// if the upload produced no key.
    ///
    /// `data` is shared (`Arc`) so the raster cache and the image cache can
    /// reference the same allocation.
    fn upload(
        &self,
        hash: u64,
        data: std::sync::Arc<Vec<u8>>,
        width: u32,
        height: u32,
    ) -> Option<ImageKey>;
}

/// Inline raster sink: pushes CPU-rasterized images directly into the display
/// list in document order, instead of deferring them for a later replay.
///
/// Rasters carry no spatial id — their geometry is baked into absolute layout
/// space — so they are pushed with the *outer* SVG element's `spatial_id` and
/// `clip_chain_id`, plus the fragment `clip_rect` and primitive `flags`, exactly
/// as the old replay path did via `common_properties`.
pub struct RasterSink<'a> {
    pub uploader: &'a dyn RasterImageUploader,
    /// Outer SVG element spatial id.
    pub spatial_id: SpatialId,
    /// Outer SVG element clip chain (clip-path/mask).
    pub clip_chain_id: ClipChainId,
    /// Fragment clip rect, mirroring `common_properties`.
    pub clip_rect: LayoutRect,
    /// Style primitive flags, mirroring `common_properties`.
    pub flags: PrimitiveFlags,
    /// Document origin (`svg_origin`); added to each raster's position.
    pub origin: LayoutPoint,
    /// Optional raster cache: when present, `rasterize_bez` reuses pixels for
    /// unchanged shape content instead of re-running vello_cpu.
    pub raster_cache: Option<&'a dyn RasterCache>,
    /// Whether cache misses may be rasterized asynchronously (Phase 3): the
    /// shape is skipped for this frame and appears after the cache is filled
    /// and a rendering update is requested.
    pub allow_async: bool,
}

impl RasterSink<'_> {
    /// Upload `raster` and push it as a single image display item.
    pub(crate) fn emit(&self, wr: &mut DisplayListBuilder, raster: RasterizedImage) {
        let Some(key) = self.uploader.upload(
            raster.content_hash,
            raster.data,
            raster.width,
            raster.height,
        ) else {
            return;
        };
        let img_rect = LayoutRect::from_origin_and_size(
            LayoutPoint::new(self.origin.x + raster.x, self.origin.y + raster.y),
            LayoutSize::new(
                raster.width as f32 / raster.scale,
                raster.height as f32 / raster.scale,
            ),
        );
        let common = CommonItemProperties {
            clip_rect: self.clip_rect,
            spatial_id: self.spatial_id,
            clip_chain_id: self.clip_chain_id,
            flags: self.flags,
        };
        wr.push_image(
            &common,
            img_rect,
            ImageRendering::Auto,
            AlphaType::PremultipliedAlpha,
            key,
            ColorF::WHITE,
        );
    }
}
