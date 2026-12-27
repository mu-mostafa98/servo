/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Strict scalar newtypes that turn unit and id-vs-url mix-ups into compile-time errors instead of silent runtime bugs.

use std::fmt;

use malloc_size_of_derive::MallocSizeOf;

/// An opacity value, clamped to the valid `[0, 1]` range on construction.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, MallocSizeOf)]
pub struct Opacity(f32);

impl Opacity {
    /// Fully opaque.
    pub const ONE: Opacity = Opacity(1.0);

    /// Construct an opacity, clamping out-of-range values to `[0, 1]`.
    pub fn new(value: f32) -> Opacity {
        Opacity(value.clamp(0.0, 1.0))
    }

    /// The raw `f32` value in `[0, 1]`.
    pub fn get(self) -> f32 {
        self.0
    }
}

impl Default for Opacity {
    fn default() -> Self {
        Opacity::ONE
    }
}

/// An element id (a fragment identifier without the leading `#`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, MallocSizeOf)]
pub struct Id(String);

impl Id {
    /// Construct an id from any string-like value.
    pub fn new(id: impl Into<String>) -> Id {
        Id(id.into())
    }

    /// The raw id string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A length in the current user coordinate system (a `f32` scalar, but typed so it can't be confused with an opacity, ratio, angle, or id).
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, MallocSizeOf)]
pub struct Length(f32);

impl Length {
    /// Zero length.
    pub const ZERO: Length = Length(0.0);

    /// Construct a length from a raw value.
    pub fn new(value: f32) -> Length {
        Length(value)
    }

    /// The raw `f32` value.
    pub fn get(self) -> f32 {
        self.0
    }
}

impl Default for Length {
    fn default() -> Self {
        Length::ZERO
    }
}

/// A length that is either an absolute user-space length or a fraction (0..1) of a reference-box dimension, resolved at render time against the clipped ...
#[derive(Debug, Clone, Copy, PartialEq, MallocSizeOf)]
pub enum LengthOrPercent {
    /// An absolute user-space length.
    Length(Length),
    /// A fraction (0..1) of a reference-box dimension.
    Percent(f32),
}

impl LengthOrPercent {
    /// An absolute length from a raw `f32` user-space value.
    pub fn px(value: f32) -> LengthOrPercent {
        LengthOrPercent::Length(Length::new(value))
    }

    /// A percentage fraction from a raw 0..1 value.
    pub fn percent(fraction: f32) -> LengthOrPercent {
        LengthOrPercent::Percent(fraction)
    }

    /// Resolve against a basis length (the reference-box dimension this value is a fraction of).
    pub fn resolve(self, basis: f32) -> f32 {
        match self {
            LengthOrPercent::Length(l) => l.get(),
            LengthOrPercent::Percent(p) => basis * p,
        }
    }
}
