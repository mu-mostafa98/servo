/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! An unresolved CSS `clip-path` basic shape.

use malloc_size_of_derive::MallocSizeOf;

use crate::model::geometry::PathData;
use crate::model::style::FillRule;
use crate::model::units::LengthOrPercent;

/// A resolved-or-defaulted radius for a `circle()`/`ellipse()`.
#[derive(Debug, Clone, Copy, PartialEq, MallocSizeOf)]
pub enum ShapeRadius {
    /// An explicit `<length-percentage>`.
    Value(LengthOrPercent),
    /// Distance to the closest side of the reference box.
    ClosestSide,
    /// Distance to the farthest side of the reference box.
    FarthestSide,
    /// Distance from the reference-box center to a corner.
    Corner,
}

/// A CSS `clip-path` basic shape, carried inline on a [`NodeStyle`].
#[derive(Debug, Clone, MallocSizeOf)]
pub enum BasicShapeClip {
    /// `circle(<r> at <cx> <cy>)`.
    Circle {
        cx: LengthOrPercent,
        cy: LengthOrPercent,
        r: ShapeRadius,
    },
    /// `ellipse(<rx> <ry> at <cx> <cy>)`.
    Ellipse {
        cx: LengthOrPercent,
        cy: LengthOrPercent,
        rx: ShapeRadius,
        ry: ShapeRadius,
    },
    /// `inset(<top> <right> <bottom> <left> round <rx> <ry>)`.
    Inset {
        top: LengthOrPercent,
        right: LengthOrPercent,
        bottom: LengthOrPercent,
        left: LengthOrPercent,
        rx: LengthOrPercent,
        ry: LengthOrPercent,
    },
    /// `polygon(<fill-rule>, <x> <y>, …)`.
    Polygon {
        points: Vec<BasicShapePoint>,
        fill_rule: FillRule,
    },
    /// `path(<fill-rule>, "<d>")`.
    Path {
        path: PathData,
        fill_rule: FillRule,
    },
}

/// A polygon point whose coordinates are still unresolved [`LengthOrPercent`]s.
#[derive(Debug, Clone, Copy, PartialEq, MallocSizeOf)]
pub struct BasicShapePoint {
    pub x: LengthOrPercent,
    pub y: LengthOrPercent,
}
