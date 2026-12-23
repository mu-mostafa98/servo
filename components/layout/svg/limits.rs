/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Numeric caps on SVG geometry and expansion (security layer 4).

/// Maximum width or height of a `viewBox` / nested viewport, in user units.
pub(crate) const MAX_VIEWPORT_DIMENSION: f32 = 1.0e7;

/// Maximum magnitude of any shape geometry coordinate or dimension (`x`/`y`, `width`/`height`, circle/ellipse center and radii, line endpoints), in user ...
pub(crate) const MAX_GEOMETRY_LENGTH: f32 = 1.0e7;

/// Maximum number of path segments accepted from a `d` attribute.
pub(crate) const MAX_PATH_SEGMENTS: usize = 1_000_000;

/// Maximum number of coordinate pairs accepted from a `points` attribute.
pub(crate) const MAX_POINTS: usize = 1_000_000;

/// Maximum stroke width, in user units.
pub(crate) const MAX_STROKE_WIDTH: f32 = 1.0e5;

/// Maximum `stroke-miterlimit`.
pub(crate) const MAX_MITER_LIMIT: f32 = 1000.0;

/// Maximum number of entries in a `stroke-dasharray`.
pub(crate) const MAX_DASH_COUNT: usize = 1024;

/// Maximum magnitude of a single dash length or dash offset, in user units.
pub(crate) const MAX_DASH_LENGTH: f32 = 1.0e7;

/// Maximum `stdDeviation` for `feGaussianBlur` / `feDropShadow`.
pub(crate) const MAX_STD_DEVIATION: f32 = 1024.0;

/// Maximum resolved `font-size`, in CSS pixels.
pub(crate) const MAX_FONT_SIZE: f32 = 10000.0;
