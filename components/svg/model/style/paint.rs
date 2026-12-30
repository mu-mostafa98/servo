/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG fill and stroke properties — pure data types, no WebRender dependency.

use malloc_size_of_derive::MallocSizeOf;

use super::paint_servers::PaintServer;
use crate::model::document::{DefRef, MarkerDef};
use crate::model::units::{Length, Opacity};

/// SVG fill properties.
#[derive(Debug, Clone, MallocSizeOf)]
pub struct FillParams {
    /// The paint applied to the interior — a solid color, gradient, or pattern.
    pub paint_server: Option<PaintServer>,
    pub opacity: Opacity,
    pub fill_rule: FillRule,
}

/// SVG fill rule: determines how overlapping regions are filled.
#[derive(Debug, Clone, Copy, PartialEq, MallocSizeOf)]
pub enum FillRule {
    NonZero,
    EvenOdd,
}

/// SVG stroke properties.
#[derive(Debug, Clone, MallocSizeOf)]
pub struct StrokeParams {
    /// The paint applied to the stroke — a solid color, gradient, or pattern.
    pub paint_server: Option<PaintServer>,
    pub opacity: Opacity,
    pub width: Length,
    pub line_cap: LineCap,
    pub line_join: LineJoin,
    pub miter_limit: f32,
    pub dash_array: Option<Vec<f32>>,
    pub dash_offset: f32,
}

/// SVG line cap style — how the ends of open paths are rendered.
#[derive(Debug, Clone, Copy, PartialEq, MallocSizeOf)]
pub enum LineCap {
    Butt,
    Round,
    Square,
}

/// SVG line join style — how corners are rendered in a polyline/polygon.
#[derive(Debug, Clone, Copy, PartialEq, MallocSizeOf)]
pub enum LineJoin {
    Miter,
    /// Miter join clipped flat at `miter_limit × width` (SVG 2 `miter-clip`) instead of falling back to a bevel.
    MiterClip,
    Round,
    Bevel,
    /// Circular arc join (SVG 2 `arcs`).
    Arcs,
}

/// Marker references attached to a shape (`marker-start`, `marker-mid`, `marker-end`), each holding a [`DefRef`] to a [`MarkerDef`] — a raw `#id` during ...
#[derive(Debug, Clone, Default, MallocSizeOf)]
pub struct MarkerRefs {
    pub start: Option<DefRef<MarkerDef>>,
    pub mid: Option<DefRef<MarkerDef>>,
    pub end: Option<DefRef<MarkerDef>>,
}
