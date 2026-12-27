/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG shape geometry construction from DOM elements.

use script::layout_dom::ServoLayoutElement;
use servo_svg::element::{Circle, Ellipse, Line, Path, Polygon, Polyline, Rectangle, Shape};
use servo_svg::geometry::{PathCommand, PathData, Point};
use servo_svg::units::Length;
use style::values::computed::{Length as CssLength, LengthPercentage};
use style::values::generics::length::GenericLengthPercentageOrAuto;

use crate::svg::limits::{MAX_GEOMETRY_LENGTH, MAX_PATH_SEGMENTS};
use crate::svg::primitives::attrs::{get_attr, parse_length_resolved, parse_points};

const SVG_DEFAULT_FONT_SIZE: f32 = 16.0;


/// Build a [`Shape`] from a DOM element using computed values when available.
pub(crate) fn build_shape(
    element: &ServoLayoutElement,
    tag_name: &str,
    computed: Option<&style::properties::ComputedValues>,
    vw: f32,
    vh: f32,
) -> Option<Shape> {
    let fs = SVG_DEFAULT_FONT_SIZE;
    let get = |name: &str| get_attr(element, name);

    match tag_name {
        "rect" => parse_rect(element, &get, fs, computed, vw, vh),
        "circle" => parse_circle(element, &get, fs, computed, vw, vh),
        "ellipse" => parse_ellipse(element, &get, fs, computed, vw, vh),
        "line" => parse_line(&get, fs, vw, vh),
        "polyline" => parse_polyline(&get),
        "polygon" => parse_polygon(&get),
        "path" => parse_path(&get, computed),
        _ => None,
    }
}


fn parse_rect(
    _element: &ServoLayoutElement,
    get: &dyn Fn(&str) -> Option<String>,
    fs: f32,
    computed: Option<&style::properties::ComputedValues>,
    vw: f32,
    vh: f32,
) -> Option<Shape> {
    let w = dom_length("width", get, fs);
    let h = dom_length("height", get, fs);
    if w < 0.0 || h < 0.0 {
        return None;
    }
    let (x, y, rx, ry) = match computed {
        Some(cv) => {
            let svg = cv.get_svg();
            (
                resolve_length_percentage(&svg.slow_clone_x(), vw),
                resolve_length_percentage(&svg.slow_clone_y(), vh),
                match svg.slow_clone_rx() {
                    GenericLengthPercentageOrAuto::LengthPercentage(nn_lp) => {
                        resolve_radius(&nn_lp.0, w)
                    },
                    _ => None,
                },
                match svg.slow_clone_ry() {
                    GenericLengthPercentageOrAuto::LengthPercentage(nn_lp) => {
                        resolve_radius(&nn_lp.0, h)
                    },
                    _ => None,
                },
            )
        },
        None => (
            dom_length_resolved("x", get, fs, vw),
            dom_length_resolved("y", get, fs, vh),
            parse_radius("rx", get, fs, w),
            parse_radius("ry", get, fs, h),
        ),
    };
    Some(Shape::Rect(Rectangle {
        x: Length::new(x),
        y: Length::new(y),
        width: Length::new(w),
        height: Length::new(h),
        rx: rx.map(Length::new),
        ry: ry.map(Length::new),
        path_length: parse_path_length(get),
    }))
}

fn parse_circle(
    _element: &ServoLayoutElement,
    get: &dyn Fn(&str) -> Option<String>,
    fs: f32,
    computed: Option<&style::properties::ComputedValues>,
    vw: f32,
    vh: f32,
) -> Option<Shape> {
    let r = match computed {
        Some(cv) => cv
            .get_svg()
            .slow_clone_r()
            .0
            .to_length()
            .map(|l| clamp_geometry_length(l.px()))
            .unwrap_or(0.0)
            .max(0.0),
        None => dom_length("r", get, fs).max(0.0),
    };
    if r <= 0.0 {
        return None;
    }
    let (cx, cy) = match computed {
        Some(cv) => {
            let svg = cv.get_svg();
            (
                resolve_length_percentage(&svg.slow_clone_cx(), vw),
                resolve_length_percentage(&svg.slow_clone_cy(), vh),
            )
        },
        None => (
            dom_length_resolved("cx", get, fs, vw),
            dom_length_resolved("cy", get, fs, vh),
        ),
    };
    Some(Shape::Circle(Circle {
        cx: Length::new(cx),
        cy: Length::new(cy),
        r: Length::new(r),
        path_length: parse_path_length(get),
    }))
}

fn parse_ellipse(
    _element: &ServoLayoutElement,
    get: &dyn Fn(&str) -> Option<String>,
    fs: f32,
    computed: Option<&style::properties::ComputedValues>,
    vw: f32,
    vh: f32,
) -> Option<Shape> {
    // SVG 2: `rx`/`ry` accept `auto`.
    let rx = match computed {
        Some(cv) => match cv.get_svg().slow_clone_rx() {
            GenericLengthPercentageOrAuto::LengthPercentage(nn_lp) => resolve_radius(&nn_lp.0, vw),
            _ => None,
        },
        None => parse_radius("rx", get, fs, vw),
    };
    let ry = match computed {
        Some(cv) => match cv.get_svg().slow_clone_ry() {
            GenericLengthPercentageOrAuto::LengthPercentage(nn_lp) => resolve_radius(&nn_lp.0, vh),
            _ => None,
        },
        None => parse_radius("ry", get, fs, vh),
    };
    let (cx, cy) = match computed {
        Some(cv) => {
            let svg = cv.get_svg();
            (
                resolve_length_percentage(&svg.slow_clone_cx(), vw),
                resolve_length_percentage(&svg.slow_clone_cy(), vh),
            )
        },
        None => (
            dom_length_resolved("cx", get, fs, vw),
            dom_length_resolved("cy", get, fs, vh),
        ),
    };
    Some(Shape::Ellipse(Ellipse {
        cx: Length::new(cx),
        cy: Length::new(cy),
        rx: rx.map(Length::new),
        ry: ry.map(Length::new),
        path_length: parse_path_length(get),
    }))
}

fn parse_line(get: &dyn Fn(&str) -> Option<String>, fs: f32, vw: f32, vh: f32) -> Option<Shape> {
    Some(Shape::Line(Line {
        x1: Length::new(dom_length_resolved("x1", get, fs, vw)),
        y1: Length::new(dom_length_resolved("y1", get, fs, vh)),
        x2: Length::new(dom_length_resolved("x2", get, fs, vw)),
        y2: Length::new(dom_length_resolved("y2", get, fs, vh)),
        path_length: parse_path_length(get),
    }))
}

fn parse_polyline(get: &dyn Fn(&str) -> Option<String>) -> Option<Shape> {
    Some(Shape::Polyline(Polyline {
        points: parse_points(get),
        path_length: parse_path_length(get),
    }))
}

fn parse_polygon(get: &dyn Fn(&str) -> Option<String>) -> Option<Shape> {
    Some(Shape::Polygon(Polygon {
        points: parse_points(get),
        path_length: parse_path_length(get),
    }))
}

fn parse_path(
    get: &dyn Fn(&str) -> Option<String>,
    computed: Option<&style::properties::ComputedValues>,
) -> Option<Shape> {
    // `d` is a CSS property (`DProperty`); when Stylo resolved this element, read the computed value (which the CSS animation machinery mutates) so ...
    let d = match computed {
        Some(cv) => match cv.get_svg().slow_clone_d() {
            style::values::specified::DProperty::Path(data) => path_data_to_string(&data)?,
            style::values::specified::DProperty::None => return None,
        },
        None => get("d")?,
    };
    kurbo::BezPath::from_svg(&d).ok().and_then(|bez| {
        if bez.elements().len() > MAX_PATH_SEGMENTS {
            return None;
        }
        Some(Shape::Path(Path {
            path: bez_to_path_data(&bez),
            path_length: parse_path_length(get),
        }))
    })
}

/// Serialize a stylo [`style::values::specified::SVGPathData`] back to its raw SVG path string (no `path("…")` wrapper, no quotes) so `kurbo` can ...
pub(crate) fn path_data_to_string(data: &style::values::specified::SVGPathData) -> Option<String> {
    let mut out = String::new();
    {
        let mut writer = style_traits::CssWriter::new(&mut out);
        data.to_css(&mut writer, false).ok()?;
    }
    Some(out)
}

/// Convert a parsed [`kurbo::BezPath`] into the model's pure [`PathData`].
pub(crate) fn bez_to_path_data(bez: &kurbo::BezPath) -> PathData {
    let commands = bez
        .elements()
        .iter()
        .map(|el| match el {
            kurbo::PathEl::MoveTo(p) => PathCommand::MoveTo(Point::new(p.x as f32, p.y as f32)),
            kurbo::PathEl::LineTo(p) => PathCommand::LineTo(Point::new(p.x as f32, p.y as f32)),
            kurbo::PathEl::QuadTo(c, p) => PathCommand::QuadTo(
                Point::new(c.x as f32, c.y as f32),
                Point::new(p.x as f32, p.y as f32),
            ),
            kurbo::PathEl::CurveTo(c1, c2, p) => PathCommand::CurveTo(
                Point::new(c1.x as f32, c1.y as f32),
                Point::new(c2.x as f32, c2.y as f32),
                Point::new(p.x as f32, p.y as f32),
            ),
            kurbo::PathEl::ClosePath => PathCommand::Close,
        })
        .collect();
    PathData { commands }
}


/// Convert a [`LengthPercentage`] to a pixel value, resolving percentages against `reference`.
pub(crate) fn resolve_length_percentage(lp: &LengthPercentage, reference: f32) -> f32 {
    clamp_geometry_length(lp.resolve(CssLength::new(reference)).px())
}

/// Resolve a radius [`LengthPercentage`] against `reference`, mapping a negative result to `None` (SVG 2 treats a negative radius as `auto`).
fn resolve_radius(lp: &LengthPercentage, reference: f32) -> Option<f32> {
    let v = resolve_length_percentage(lp, reference);
    (v >= 0.0).then_some(v)
}

/// Clamp a parsed geometry length to a finite magnitude so an overflowing value (e.g.
fn clamp_geometry_length(v: f32) -> f32 {
    if v.is_nan() {
        return 0.0;
    }
    v.clamp(-MAX_GEOMETRY_LENGTH, MAX_GEOMETRY_LENGTH)
}

/// Recover a geometry length whose literal overflowed `f64` (e.g.
fn overflow_geometry_length(raw: &str) -> Option<f32> {
    let s = raw.trim();
    // Only a plain numeric string can "overflow" `f64`.
    let numeric = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'));
    if !numeric {
        return None;
    }
    let n: f64 = s.parse().ok()?;
    let v = n as f32;
    (!v.is_nan()).then(|| clamp_geometry_length(v))
}

/// Parse a DOM length attribute with no percentage resolution (used for `width`/`height`/`r`, whose percentage references differ or are out of scope for ...
fn dom_length(name: &str, get: &dyn Fn(&str) -> Option<String>, fs: f32) -> f32 {
    use crate::svg::primitives::attrs::parse_length;
    match parse_length(name, get, fs) {
        Ok(v) => clamp_geometry_length(v),
        Err(_) => get(name)
            .as_deref()
            .and_then(overflow_geometry_length)
            .unwrap_or(0.0),
    }
}

/// Parse a DOM length attribute, resolving percentages against `reference`.
fn dom_length_resolved(
    name: &str,
    get: &dyn Fn(&str) -> Option<String>,
    fs: f32,
    reference: f32,
) -> f32 {
    match parse_length_resolved(name, get, fs, reference) {
        Ok(v) => clamp_geometry_length(v),
        Err(_) => get(name)
            .as_deref()
            .and_then(overflow_geometry_length)
            .unwrap_or(0.0),
    }
}

/// Parse a DOM radius attribute (`rx`/`ry`), resolving percentages against `reference` and mapping a negative value to `None` (SVG 2: `auto`).
fn parse_radius(
    name: &str,
    get: &dyn Fn(&str) -> Option<String>,
    fs: f32,
    reference: f32,
) -> Option<f32> {
    let v = match parse_length_resolved(name, get, fs, reference) {
        Ok(v) => clamp_geometry_length(v),
        Err(_) => get(name)
            .as_deref()
            .and_then(overflow_geometry_length)
            .unwrap_or(0.0),
    };
    (v >= 0.0).then_some(v)
}

/// Parse the `pathLength` presentation attribute (a positive number).
fn parse_path_length(get: &dyn Fn(&str) -> Option<String>) -> Option<f32> {
    get("pathLength")
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|&n| n.is_finite() && n > 0.0)
}
