/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG geometric shapes — a single module for all `<shape>` elements.

use malloc_size_of_derive::MallocSizeOf;

use crate::model::geometry::{PathData, Point};
use crate::model::units::Length;

/// SVG `<rect>` element.
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub struct Rectangle {
    pub x: Length,
    pub y: Length,
    pub width: Length,
    pub height: Length,
    pub rx: Option<Length>,
    pub ry: Option<Length>,
    /// The `pathLength` presentation attribute (a positive number), or `None`.
    pub path_length: Option<f32>,
}

/// SVG `<circle>` element.
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub struct Circle {
    pub cx: Length,
    pub cy: Length,
    pub r: Length,
    pub path_length: Option<f32>,
}

/// SVG `<ellipse>` element.
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub struct Ellipse {
    pub cx: Length,
    pub cy: Length,
    pub rx: Option<Length>,
    pub ry: Option<Length>,
    pub path_length: Option<f32>,
}

/// SVG `<line>` element.
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub struct Line {
    pub x1: Length,
    pub y1: Length,
    pub x2: Length,
    pub y2: Length,
    pub path_length: Option<f32>,
}

/// SVG `<polyline>` element — an open sequence of connected line segments.
#[derive(Debug, Clone, MallocSizeOf)]
pub struct Polyline {
    pub points: Vec<Point>,
    pub path_length: Option<f32>,
}

/// SVG `<polygon>` element — a closed shape formed by connected line segments.
#[derive(Debug, Clone, MallocSizeOf)]
pub struct Polygon {
    pub points: Vec<Point>,
    pub path_length: Option<f32>,
}

/// SVG `<path>` element with its `d` attribute parsed into a [`PathData`].
#[derive(Debug, Clone, MallocSizeOf)]
pub struct Path {
    pub path: PathData,
    pub path_length: Option<f32>,
}

/// An SVG geometric shape.
#[derive(Debug, Clone, MallocSizeOf)]
pub enum Shape {
    Rect(Rectangle),
    Circle(Circle),
    Ellipse(Ellipse),
    Line(Line),
    Polyline(Polyline),
    Polygon(Polygon),
    Path(Path),
}

impl Shape {
    /// The shape's `pathLength` presentation attribute, if specified.
    pub fn path_length(&self) -> Option<f32> {
        match self {
            Shape::Rect(r) => r.path_length,
            Shape::Circle(c) => c.path_length,
            Shape::Ellipse(e) => e.path_length,
            Shape::Line(l) => l.path_length,
            Shape::Polyline(p) => p.path_length,
            Shape::Polygon(p) => p.path_length,
            Shape::Path(p) => p.path_length,
        }
    }

    /// The equivalent [`Rectangle`] for a rect/circle/ellipse, else `None`.
    pub fn to_rect(&self) -> Option<Rectangle> {
        match self {
            Shape::Rect(r) => Some(*r),
            Shape::Circle(c) => c.to_ellipse().to_rect(),
            Shape::Ellipse(e) => e.to_rect(),
            _ => None,
        }
    }
}

impl Rectangle {
    /// Resolve the `auto` corner radii to used values.
    pub fn resolved_radii(&self) -> (Length, Length) {
        (
            self.rx.or(self.ry).unwrap_or(Length::new(0.0)),
            self.ry.or(self.rx).unwrap_or(Length::new(0.0)),
        )
    }
}

impl Ellipse {
    /// Resolve the `auto` radii to concrete used values.
    pub fn resolved_radii(&self) -> Option<(Length, Length)> {
        match (self.rx, self.ry) {
            (Some(rx), Some(ry)) => Some((rx, ry)),
            (Some(r), None) => Some((r, r)),
            (None, Some(r)) => Some((r, r)),
            (None, None) => None,
        }
    }

    /// Convert to an equivalent [`Rectangle`] with 100% corner radii.
    pub fn to_rect(&self) -> Option<Rectangle> {
        let (rx, ry) = self.resolved_radii()?;
        if rx.get() <= 0.0 || ry.get() <= 0.0 {
            return None;
        }
        Some(Rectangle {
            x: Length::new(self.cx.get() - rx.get()),
            y: Length::new(self.cy.get() - ry.get()),
            width: Length::new(rx.get() * 2.0),
            height: Length::new(ry.get() * 2.0),
            rx: Some(rx),
            ry: Some(ry),
            path_length: self.path_length,
        })
    }
}

impl Circle {
    /// Convert to an equivalent [`Ellipse`] with equal radii.
    pub fn to_ellipse(&self) -> Ellipse {
        Ellipse {
            cx: self.cx,
            cy: self.cy,
            rx: Some(self.r),
            ry: Some(self.r),
            path_length: self.path_length,
        }
    }
}
