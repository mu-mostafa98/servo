/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG transform types.

use malloc_size_of_derive::MallocSizeOf;

/// A single SVG transform operation, in the order it was specified.
#[derive(Debug, Clone, MallocSizeOf)]
pub enum TransformOp {
    /// Translate by `(tx, ty)` in user units.
    Translate(f32, f32),
    /// Scale by `(sx, sy)` (uniform when the two are equal).
    Scale(f32, f32),
    /// Rotate by `angle_deg` degrees around the pivot `(cx, cy)`.
    Rotate(f32, f32, f32),
    /// Skew along the X axis by the given angle in degrees.
    SkewX(f32),
    /// Skew along the Y axis by the given angle in degrees.
    SkewY(f32),
    /// Arbitrary 2D transform matrix: matrix(a, b, c, d, e, f).
    Matrix([f32; 6]),
}
