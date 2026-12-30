/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG viewport types — `viewBox`, `preserveAspectRatio`, and viewport info.

use malloc_size_of_derive::MallocSizeOf;

use crate::model::units::Length;

/// SVG `preserveAspectRatio` alignment type.
#[derive(Debug, Clone, Copy, PartialEq, MallocSizeOf)]
pub enum AspectAlign {
    None,
    XMinYMin,
    XMidYMin,
    XMaxYMin,
    XMinYMid,
    XMidYMid,
    XMaxYMid,
    XMinYMax,
    XMidYMax,
    XMaxYMax,
}

/// SVG `preserveAspectRatio` meet-or-slice.
#[derive(Debug, Clone, Copy, PartialEq, MallocSizeOf)]
pub enum MeetOrSlice {
    Meet,
    Slice,
}

/// Parsed `preserveAspectRatio` value.
#[derive(Debug, Clone, Copy, PartialEq, MallocSizeOf)]
pub struct AspectRatio {
    pub align: AspectAlign,
    pub meet_or_slice: MeetOrSlice,
}

impl Default for AspectRatio {
    fn default() -> Self {
        // SVG spec: viewBox alone implies preserveAspectRatio="xMidYMid meet".
        AspectRatio {
            align: AspectAlign::XMidYMid,
            meet_or_slice: MeetOrSlice::Meet,
        }
    }
}

/// SVG `viewBox` attribute.
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub struct ViewBox {
    pub min_x: Length,
    pub min_y: Length,
    pub width: Length,
    pub height: Length,
}

/// Common viewport state shared by the root and nested `<svg>` elements — size, `viewBox` fitting, and clip policy.
#[derive(Debug, Clone, MallocSizeOf)]
pub struct ViewportInfo {
    pub width: Length,
    pub height: Length,
    pub view_box: Option<ViewBox>,
    /// When true, the viewport clip is omitted (CSS `overflow: visible`).
    pub overflow_visible: bool,
    /// Parsed preserveAspectRatio (defaults to xMidYMid meet).
    pub aspect_ratio: Option<AspectRatio>,
}

/// Viewport established by a nested `<svg>` element.
#[derive(Debug, Clone, MallocSizeOf)]
pub struct SvgViewport {
    /// Position of the viewport in the parent user coordinate system.
    pub x: Length,
    pub y: Length,
    /// Size, `viewBox`, and clip policy shared with the root [`ViewportInfo`].
    pub viewport: ViewportInfo,
}
