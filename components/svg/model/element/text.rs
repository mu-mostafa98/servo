/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG `<text>` element — text content with positioning.

use malloc_size_of_derive::MallocSizeOf;

use crate::model::resource::ResourceKey;

/// A pre-shaped glyph with position and advance.
#[derive(Debug, Clone, MallocSizeOf)]
pub struct ShapedGlyph {
    /// X position of this glyph (cumulative, includes previous advances).
    pub x: f32,
    /// Y position (baseline).
    pub y: f32,
    /// Advance width to the next glyph.
    pub advance: f32,
    /// Font-internal glyph ID for WebRender's `GlyphInstance`.
    pub glyph_id: u32,
    /// Character this glyph represents.
    pub character: char,
    /// The font this glyph was shaped with.
    pub font_instance_key: Option<ResourceKey>,
    /// Flattened glyph outline as a list of closed contours, in font-size scaled pixels with SVG y-down orientation, relative to the glyph's baseline origin.
    pub outline: Option<Vec<Vec<(f32, f32)>>>,
}

/// A single text span within an SVG `<text>` or `<tspan>` element.
#[derive(Debug, Clone, MallocSizeOf)]
pub struct TextSpan {
    /// The text content.
    pub text: String,
    /// Per-character absolute X coordinates (SVG `x`, §11.5.2).
    pub x: Vec<f32>,
    /// Per-character absolute Y coordinates (SVG `y`), like [`Self::x`].
    pub y: Vec<f32>,
    /// Per-character X offsets (SVG `dx` attribute).
    pub dx: Vec<f32>,
    /// Per-character Y offsets (SVG `dy` attribute).
    pub dy: Vec<f32>,
    /// Per-character rotation angles in degrees (SVG `rotate` attribute).
    pub rotate: Vec<f32>,
    /// Pre-shaped glyph positions (from font subsystem).
    pub glyphs: Vec<ShapedGlyph>,
    /// Text alignment anchor.
    pub text_anchor: TextAnchor,
    /// Right-to-left text (`direction="rtl"`).
    pub rtl: bool,
    /// Vertical baseline alignment (SVG `dominant-baseline`).
    pub dominant_baseline: DominantBaseline,
    /// Opaque font instance key for glyph rendering.
    pub font_instance_key: Option<ResourceKey>,
    /// Horizontal pen offset accumulated from preceding sibling runs in the same `<text>` inline flow.
    pub advance_offset: f32,
    /// Resolved font size in CSS pixels, captured during shaping.
    pub font_size: f32,
    /// The `textLength` target (SVG §11.6): the run is scaled so its total advance equals this length.
    pub text_length: Option<f32>,
    /// How `textLength` is applied (§11.6.1): `spacing` adjusts only the inter-glyph space (glyphs keep their natural size); `spacingAndGlyphs` also scales ...
    pub length_adjust: LengthAdjust,
    /// Horizontal scale factor applied to the glyph *outlines* for `lengthAdjust="spacingAndGlyphs"`.
    pub glyph_hscale: f32,
}

impl TextSpan {
    /// The span's X origin — the first `x` value, or `0.0` when no explicit X.
    pub fn origin_x(&self) -> f32 {
        self.x.first().copied().unwrap_or(0.0)
    }

    /// The span's Y origin — the first `y` value, or `0.0` when no explicit Y.
    pub fn origin_y(&self) -> f32 {
        self.y.first().copied().unwrap_or(0.0)
    }

    /// Total advance width of all glyphs in this span (or estimated text width when no glyphs are shaped yet).
    pub fn total_advance(&self) -> f32 {
        if let Some(last) = self.glyphs.last() {
            let total = last.x + last.advance;
            // Trailing whitespace is normally shaped into a real (inkless) glyph, so `last` already carries its advance.
            if last.character.is_whitespace() {
                return total;
            }
            let trailing_ws = self
                .text
                .chars()
                .rev()
                .take_while(|c| c.is_whitespace())
                .count();
            total + trailing_ws as f32 * 4.0
        } else {
            self.text.chars().count() as f32 * 8.0
        }
    }
}

/// Vertical alignment of the text relative to the `y` coordinate (SVG `dominant-baseline`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, MallocSizeOf)]
pub enum DominantBaseline {
    /// Alphabetic baseline (the default).
    #[default]
    Auto,
    /// Top of the em box (`text-before-edge`).
    TextBeforeEdge,
    /// Bottom of the em box (`text-after-edge`).
    TextAfterEdge,
    /// Hanging baseline (top of the em box, for scripts such as Devanagari).
    Hanging,
    /// Middle of the x-height (a little above `Central`).
    Middle,
    /// Center of the em box.
    Central,
    /// Ideographic baseline (bottom of the ideographic em box).
    Ideographic,
    /// Alphabetic baseline (explicit `alphabetic`, same as the default).
    Alphabetic,
    /// Mathematical baseline (center of the math em box).
    Mathematical,
}

/// Text alignment anchor point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, MallocSizeOf)]
pub enum TextAnchor {
    Start,
    Middle,
    End,
}

impl TextAnchor {
    /// Horizontal offset to apply so the text anchor aligns correctly.
    pub fn alignment_offset(&self) -> f32 {
        match self {
            TextAnchor::Start => 0.0,
            TextAnchor::Middle => -0.5,
            TextAnchor::End => -1.0,
        }
    }
}

/// How `textLength` is applied to a text run (SVG `lengthAdjust` attribute).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, MallocSizeOf)]
pub enum LengthAdjust {
    /// Only the space between glyphs is adjusted; glyphs keep their natural size.
    #[default]
    Spacing,
    /// Both the advance and the glyph outlines are scaled horizontally.
    SpacingAndGlyphs,
}
