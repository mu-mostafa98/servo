/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! `stroke` / `stroke-*` — the `ComputedValues` → [`StrokeParams`] bridge and
//! the matching presentation-attribute application.

use script::layout_dom::ServoLayoutElement;
use servo_svg::style::paint_servers::PaintServer;
use servo_svg::style::{LineCap, LineJoin, NodeStyle, StrokeParams};
use servo_svg::units::{Id, Length, Opacity};
use style::values::computed::svg::{SVGOpacity, SVGStrokeDashArray};
use style::values::generics::svg::SVGLength;
use svgtypes::Color as SvgColor;

use super::{FromComputedValues, ResolvedPaint, resolve_svg_paint};
use crate::svg::limits::{MAX_DASH_COUNT, MAX_DASH_LENGTH, MAX_MITER_LIMIT, MAX_STROKE_WIDTH};
use crate::svg::primitives::attrs::{
    SVG_DEFAULT_FONT_SIZE, get_attr, parse_inline_style_prop, parse_length_token,
};
use crate::svg::primitives::paint::parse_paint_server;

impl FromComputedValues for StrokeParams {
    fn from_computed_values(
        values: &style::properties::ComputedValues,
        current_color: &SvgColor,
    ) -> Option<Self> {
        let inherited_svg = values.get_inherited_svg();
        let paint = resolve_svg_paint(&inherited_svg.stroke, current_color);
        let opacity = match inherited_svg.stroke_opacity {
            SVGOpacity::Opacity(opacity) => Opacity::new(opacity),
            _ => Opacity::ONE,
        };
        let width = match &inherited_svg.stroke_width {
            SVGLength::LengthPercentage(nn_lp) => {
                nn_lp.0.to_length().map(|l| l.px()).unwrap_or(0.0)
            },
            _ => 1.0,
        }
        .max(0.0)
        .min(MAX_STROKE_WIDTH);
        let line_cap = match inherited_svg.stroke_linecap {
            style::computed_values::stroke_linecap::T::Butt => LineCap::Butt,
            style::computed_values::stroke_linecap::T::Round => LineCap::Round,
            style::computed_values::stroke_linecap::T::Square => LineCap::Square,
        };
        let line_join = match inherited_svg.stroke_linejoin {
            style::computed_values::stroke_linejoin::T::Miter => LineJoin::Miter,
            style::computed_values::stroke_linejoin::T::Round => LineJoin::Round,
            style::computed_values::stroke_linejoin::T::Bevel => LineJoin::Bevel,
        };
        let miter_limit = inherited_svg.stroke_miterlimit.0.min(MAX_MITER_LIMIT);
        let dash_array = match &inherited_svg.stroke_dasharray {
            SVGStrokeDashArray::Values(vs) => {
                if vs.is_empty() {
                    None
                } else {
                    Some(
                        vs.iter()
                            .take(MAX_DASH_COUNT)
                            .map(|v| {
                                v.0.to_length()
                                    .map(|l| l.px())
                                    .unwrap_or(0.0)
                                    .min(MAX_DASH_LENGTH)
                            })
                            .collect(),
                    )
                }
            },
            _ => None,
        };
        let dash_offset = match &inherited_svg.stroke_dashoffset {
            SVGLength::LengthPercentage(lp) => lp.to_length().map(|l| l.px()).unwrap_or(0.0),
            _ => 0.0,
        }
        .min(MAX_DASH_LENGTH);
        match paint {
            ResolvedPaint::Color(color) => Some(StrokeParams {
                paint_server: Some(PaintServer::Solid(color)),
                opacity,
                width: Length::new(width),
                line_cap,
                line_join,
                miter_limit,
                dash_array,
                dash_offset,
            }),
            ResolvedPaint::PaintServer(id) => Some(StrokeParams {
                // An invalid/missing reference falls back to black at resolve
                // time (see `resolve_paint_server`).
                paint_server: Some(PaintServer::Ref {
                    id: Id::new(id),
                    fallback: None,
                }),
                opacity,
                width: Length::new(width),
                line_cap,
                line_join,
                miter_limit,
                dash_array,
                dash_offset,
            }),
            ResolvedPaint::NoPaint => None,
            ResolvedPaint::None => None,
        }
    }
}

pub(crate) fn apply_stroke_presentation_attrs(
    element: &ServoLayoutElement,
    style: &mut NodeStyle,
    current_color: &SvgColor,
) {
    let style_attr = get_attr(element, "style");
    let read_attr = |name: &str| -> Option<String> {
        get_attr(element, name).or_else(|| {
            style_attr
                .as_ref()
                .and_then(|s| parse_inline_style_prop(s, name))
        })
    };

    let stroke_value = match read_attr("stroke") {
        Some(v) => v,
        None => return,
    };
    if stroke_value.eq_ignore_ascii_case("none") {
        style.stroke = None;
        return;
    }

    let stroke = style.stroke.get_or_insert_with(|| StrokeParams {
        paint_server: None,
        opacity: Opacity::ONE,
        width: Length::new(1.0),
        line_cap: LineCap::Butt,
        line_join: LineJoin::Miter,
        miter_limit: 4.0,
        dash_array: None,
        dash_offset: 0.0,
    });

    stroke.paint_server = parse_paint_server(&stroke_value, current_color);
    if let Some(v) = read_attr("stroke-width") {
        // A negative `stroke-width` is an error: the declaration is ignored and
        // the initial value (1) applies. Zero is valid and means "do not
        // render the stroke".
        let width = match parse_length_token(&v, SVG_DEFAULT_FONT_SIZE) {
            Some(w) if w >= 0.0 => w.min(MAX_STROKE_WIDTH),
            _ => 1.0,
        };
        stroke.width = Length::new(width);
    }
    if let Some(v) = read_attr("stroke-opacity") {
        stroke.opacity = Opacity::new(v.parse::<f32>().unwrap_or(1.0));
    }
    if let Some(v) = read_attr("stroke-linecap") {
        stroke.line_cap = match v.trim() {
            "round" => LineCap::Round,
            "square" => LineCap::Square,
            _ => LineCap::Butt,
        };
    }
    if let Some(v) = read_attr("stroke-linejoin") {
        stroke.line_join = match v.trim() {
            "miter-clip" => LineJoin::MiterClip,
            "round" => LineJoin::Round,
            "bevel" => LineJoin::Bevel,
            "arcs" => LineJoin::Arcs,
            _ => LineJoin::Miter,
        };
    }
    if let Some(v) = read_attr("stroke-miterlimit") {
        if let Ok(ml) = v.parse::<f32>() {
            stroke.miter_limit = ml.min(MAX_MITER_LIMIT);
        }
    }
    if let Some(v) = read_attr("stroke-dasharray") {
        if v.eq_ignore_ascii_case("none") {
            stroke.dash_array = None;
        } else {
            let dashes: Vec<f32> = v
                .split(|c| c == ',' || c == ' ')
                .filter_map(|s| {
                    let t = s.trim();
                    if t.is_empty() {
                        None
                    } else {
                        t.parse::<f32>().ok().map(|d| d.min(MAX_DASH_LENGTH))
                    }
                })
                .take(MAX_DASH_COUNT)
                .collect();
            stroke.dash_array = if dashes.is_empty() {
                None
            } else {
                Some(dashes)
            };
        }
    }
    if let Some(v) = read_attr("stroke-dashoffset") {
        stroke.dash_offset = parse_length_token(&v, SVG_DEFAULT_FONT_SIZE)
            .unwrap_or(0.0)
            .min(MAX_DASH_LENGTH);
    }
}

/// Reject a negative `stroke-width` that reached the computed style.
///
/// Stylo's `<length-percentage>` parser clamps negative values to zero when it
/// synthesizes SVG presentation attributes (out-of-range values are normally
/// clamped for SVG), so a `stroke-width="-10"` becomes a computed `0`. Per the
/// SVG spec a negative stroke width is an *error*, not a value to clamp: the
/// declaration must be ignored and the initial value (1) used instead. The
/// clamped computed value can no longer tell the two apart, so re-read the
/// effective specified value (inline `style` beats the presentation attribute)
/// and restore the initial width when it was negative.
pub(crate) fn correct_invalid_stroke_width(element: &ServoLayoutElement, style: &mut NodeStyle) {
    let style_attr = get_attr(element, "style");
    let specified = style_attr
        .as_ref()
        .and_then(|s| parse_inline_style_prop(s, "stroke-width"))
        .or_else(|| get_attr(element, "stroke-width"));
    let Some(value) = specified else {
        return;
    };
    let Some(width) = parse_length_token(&value, SVG_DEFAULT_FONT_SIZE) else {
        return;
    };
    if width < 0.0 {
        if let Some(stroke) = &mut style.stroke {
            stroke.width = Length::new(1.0);
        }
    }
}

/// Re-read the raw `stroke-dashoffset` and reduce it modulo the dash pattern
/// length using f64 precision, then store the (small) reduced phase.
///
/// A huge offset such as `stroke-dashoffset="999999999"` is rounded to `1e9`
/// when it reaches us as f32 (Stylo/CSS length parsing), and `1e9 % pattern`
/// collapses to a multiple of the pattern — so the dashes start at the wrong
/// phase. Reducing the raw value in f64 first preserves the exact phase and
/// matches Chrome.
pub(crate) fn correct_dash_offset_phase(element: &ServoLayoutElement, style: &mut NodeStyle) {
    let Some(stroke) = style.stroke.as_mut() else {
        return;
    };
    let Some(dash_array) = stroke.dash_array.as_ref() else {
        return;
    };
    let pattern_len: f64 = dash_array.iter().map(|&d| d as f64).sum();
    if pattern_len <= 1e-6 {
        return;
    }
    // Only the unitless numeric form is reduced precisely; a unit-bearing value
    // is rare for `stroke-dashoffset` and keeps the existing f32 path.
    let Some(value) = get_attr(element, "stroke-dashoffset") else {
        return;
    };
    let Ok(n) = value.trim().parse::<f64>() else {
        return;
    };
    let reduced = ((n % pattern_len) + pattern_len) % pattern_len;
    stroke.dash_offset = reduced as f32;
}
