/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG properties — style and presentation attributes.
//!
//! SVG Property Reference: <https://www.w3.org/TR/SVG2/propidx.html>
//!
//! This module holds everything that can appear as a style or presentation
//! attribute: fill/stroke ([`paint`]), paint servers ([`paint_servers`]),
//! node effects (clip-path, mask, filter), plus
//! rendering hints and the combined [`NodeStyle`]. Style construction
//! (FromComputedValues, FromCssAttrs) lives in `components/layout/svg`.

pub mod paint;
pub mod paint_servers;
mod basic_shape;

pub use self::basic_shape::{BasicShapeClip, BasicShapePoint, ShapeRadius};
pub use self::paint::{FillParams, FillRule, LineCap, LineJoin, MarkerRefs, StrokeParams};
pub use self::paint_servers::PaintServer;
use crate::model::document::{ClipPathDef, DefRef, FilterDef, MaskDef};
use crate::model::units::Opacity;
use malloc_size_of_derive::MallocSizeOf;

// ======================= Visibility & Display =======================

/// Element visibility.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub enum Visibility {
    Visible,
    Hidden,
}

/// Element display type.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub enum Display {
    Inline,
    Block,
    None,
}

// ======================= Rendering Hints =======================

/// Rendering hints for SVG elements.
#[derive(Debug, Clone, MallocSizeOf)]
pub struct RenderHints {
    pub vector_effect: Option<VectorEffect>,
    pub color_rendering: Option<ColorRendering>,
    pub color_interpolation: Option<ColorInterpolation>,
    pub shape_rendering: Option<ShapeRendering>,
    pub paint_order: Option<PaintOrder>,
    // --- Spec stubs (blocked on new features) ---
    #[allow(dead_code)]
    pub text_rendering: Option<TextRendering>,
    #[allow(dead_code)]
    pub image_rendering: Option<ImageRendering>,
}

/// Controls how strokes scale under transforms.
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub enum VectorEffect {
    None,
    NonScalingStroke,
}

/// Color rendering quality hint.
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub enum ColorRendering {
    Auto,
    OptimizeSpeed,
    OptimizeQuality,
}

/// Color interpolation method.
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub enum ColorInterpolation {
    Auto,
    Srgb,
    LinearRGB,
}

/// Shape rendering quality hint.
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub enum ShapeRendering {
    Auto,
    OptimizeSpeed,
    CrispEdges,
    GeometricPrecision,
}

/// A single painting operation in the [`PaintOrder`] sequence.
#[derive(Debug, Clone, Copy, PartialEq, MallocSizeOf)]
pub enum PaintOperation {
    Fill,
    Stroke,
    Markers,
}

/// Fill/stroke/marker rendering order.
///
/// Per SVG 2, `paint-order` is `normal | [fill || stroke || markers]` — an
/// arbitrary ordering of the three painting operations.  The default order
/// (and the order any omitted operations fall back to) is fill → stroke →
/// markers, represented here as `[Fill, Stroke, Markers]`.
#[derive(Debug, Clone, Copy, PartialEq, MallocSizeOf)]
pub struct PaintOrder {
    /// The three painting operations in the order they are rendered.
    pub order: [PaintOperation; 3],
}

impl Default for PaintOrder {
    fn default() -> Self {
        PaintOrder {
            order: [
                PaintOperation::Fill,
                PaintOperation::Stroke,
                PaintOperation::Markers,
            ],
        }
    }
}

impl PaintOrder {
    /// Whether stroke should be drawn before fill.
    pub fn stroke_before_fill(&self) -> bool {
        // A paint order missing Stroke or Fill (possible only via manual
        // construction) falls back to the SVG default: fill before stroke.
        match (
            self.order.iter().position(|o| *o == PaintOperation::Stroke),
            self.order.iter().position(|o| *o == PaintOperation::Fill),
        ) {
            (Some(stroke), Some(fill)) => stroke < fill,
            _ => false,
        }
    }
}

/// Text rendering quality hint.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub enum TextRendering {
    Auto,
    OptimizeSpeed,
    OptimizeLegibility,
    GeometricPrecision,
}

/// Image rendering quality hint.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub enum ImageRendering {
    Auto,
    OptimizeSpeed,
    OptimizeQuality,
}

// ======================= Node Style =======================

/// Combined fill + stroke styling for an SVG render node.
///
/// Layout-affecting properties (transforms) live on [`SvgNode`],
/// not here — this struct only holds paint-level styling.
#[derive(Debug, Clone, MallocSizeOf)]
pub struct NodeStyle {
    pub visibility: Visibility,
    pub display: Display,
    pub fill: Option<FillParams>,
    pub stroke: Option<StrokeParams>,
    /// Fill rule for clip paths (`clip-rule`): how self-intersecting or
    /// overlapping clip shapes are filled. Defaults to `nonzero`.
    pub clip_rule: FillRule,
    pub render_hints: Option<RenderHints>,
    /// Node effects — clip-path, mask, filter. Each is a [`DefRef`]: a raw
    /// `#id` string during tree building, rewritten to a typed `Arc` handle
    /// during the post-build resolve pass.
    pub clip_path: Option<DefRef<ClipPathDef>>,
    pub mask: Option<DefRef<MaskDef>>,
    /// Inline CSS `clip-path` basic shape (`circle()`, `inset()`, `polygon()`,
    /// `path()`), when the element's `clip-path` is not a `url(#…)` reference.
    pub basic_shape_clip: Option<BasicShapeClip>,
    /// Reference to a `<filter>` element (e.g., `url(#myBlur)`).
    pub filter: Option<DefRef<FilterDef>>,
    /// Element-level opacity (the CSS `opacity` property).
    /// Applied as a multiplier on top of fill-/stroke-opacity.
    pub opacity: Opacity,
    /// Marker references (start/mid/end).
    pub markers: Option<MarkerRefs>,
    /// The `pointer-events` value used for SVG hit testing. See
    /// [`PointerEvents`].
    pub pointer_events: PointerEvents,
}

/// The `pointer-events` value used for SVG hit testing.
///
/// Servo's Stylo only parses `auto`/`none`, so the remaining keywords are read
/// from the `pointer-events` presentation attribute or inline style by the
/// layout bridge and stored here. `auto` behaves like `visiblePainted` for SVG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, MallocSizeOf)]
pub enum PointerEvents {
    None,
    VisiblePainted,
    VisibleFill,
    VisibleStroke,
    Visible,
    Painted,
    Fill,
    Stroke,
    All,
    BoundingBox,
}

impl Default for PointerEvents {
    fn default() -> Self {
        PointerEvents::VisiblePainted
    }
}

impl PointerEvents {
    /// The `visible*` keywords require `visibility: visible`; the others ignore
    /// visibility entirely.
    pub fn requires_visibility(self) -> bool {
        matches!(
            self,
            PointerEvents::VisiblePainted |
                PointerEvents::VisibleFill |
                PointerEvents::VisibleStroke |
                PointerEvents::Visible
        )
    }

    /// Whether the fill area may be a target.
    pub fn allows_fill(self) -> bool {
        matches!(
            self,
            PointerEvents::VisiblePainted |
                PointerEvents::VisibleFill |
                PointerEvents::Painted |
                PointerEvents::Fill
        )
    }

    /// Whether the stroke area may be a target.
    pub fn allows_stroke(self) -> bool {
        matches!(
            self,
            PointerEvents::VisiblePainted |
                PointerEvents::VisibleStroke |
                PointerEvents::Painted |
                PointerEvents::Stroke
        )
    }

    /// Whether the whole bounding box is the target.
    pub fn forces_bounding_box(self) -> bool {
        matches!(
            self,
            PointerEvents::Visible | PointerEvents::All | PointerEvents::BoundingBox
        )
    }
}

impl Default for NodeStyle {
    fn default() -> Self {
        NodeStyle {
            visibility: Visibility::Visible,
            display: Display::Inline,
            fill: None,
            stroke: None,
            clip_rule: FillRule::NonZero,
            render_hints: None,
            clip_path: None,
            mask: None,
            basic_shape_clip: None,
            filter: None,
            opacity: Opacity::ONE,
            markers: None,
            pointer_events: PointerEvents::VisiblePainted,
        }
    }
}

// ======================= Convenience Methods =======================

impl NodeStyle {
    /// Whether the element is visible (per the SVG `visibility` property).
    pub fn is_visible(&self) -> bool {
        matches!(self.visibility, Visibility::Visible)
    }

    /// Whether the element is displayed (per the SVG `display` property).
    /// Returns `false` for `display: none`.
    pub fn is_displayed(&self) -> bool {
        !matches!(self.display, Display::None)
    }
}
