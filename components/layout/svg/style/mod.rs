/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG style construction — bridges Servo's CSS computed values and
//! presentation attributes with the SVG engine's [`NodeStyle`] types.
//!
//! The module is split by concern:
//! - This file: the [`FromComputedValues`] bridge (trait, shared paint
//!   resolution, the [`NodeStyle`] impl) and the top-level [`build_style`]
//!   orchestration.
//! - [`fill`] / [`stroke`]: the `fill-*` / `stroke-*` presentation attributes
//!   and their `ComputedValues` → `FillParams` / `StrokeParams` impls.
//! - [`marker`] / [`filter`]: the `marker-*` / `filter` presentation
//!   attributes.

use layout_api::{LayoutElement, LayoutNode};
use script::layout_dom::{ServoLayoutElement, ServoLayoutNode};
use servo_svg::document::DefRef;
use servo_svg::style::*;
use servo_svg::transform::TransformOp;
use servo_svg::units::{Id, Opacity};
use style::color::{AbsoluteColor, ColorSpace};
use style::values::computed::Image as ComputedImage;
use style::values::computed::basic_shape::ClipPath;
use style::values::computed::svg::{SVGPaint, SVGPaintKind, VectorEffect as StyloVectorEffect};
use style::values::generics::svg::SVGPaintFallback;
use style::values::specified::box_ as stylo_box;
use svgtypes::Color as SvgColor;

use crate::context::LayoutContext;
use crate::svg::primitives::attrs::{get_attr, parse_inline_style_prop};
use crate::svg::primitives::css::{CssClassRules, apply_css_class_rules};
use crate::svg::primitives::paint::{parse_css_color_or_current, parse_paint_order};
use crate::svg::primitives::transforms::{css_transform_from_computed, parse_transform_str};

mod basic_shape;
mod fill;
mod filter;
mod marker;
mod stroke;

use self::basic_shape::basic_shape_clip_from_computed;
use self::fill::apply_fill_presentation_attrs;
use self::filter::apply_filter_attribute;
use self::marker::apply_marker_presentation_attrs;
use self::stroke::{
    apply_stroke_presentation_attrs, correct_dash_offset_phase, correct_invalid_stroke_width,
};

// ======================= FromComputedValues Trait =======================

/// Bridge from Servo's [`ComputedValues`] to SVG engine types.
pub(crate) trait FromComputedValues: Sized {
    /// `current_color` is the effective `color` for `currentColor` resolution;
    /// it may differ from the computed `color` when the SVG `color`
    /// presentation attribute (which Stylo does not synthesize) is involved.
    fn from_computed_values(
        values: &style::properties::ComputedValues,
        current_color: &SvgColor,
    ) -> Option<Self>;
}

// ======================= ResolvedPaint =======================

enum ResolvedPaint {
    Color(SvgColor),
    PaintServer(String),
    /// A paint server value with no usable reference (e.g. `url()`). SVG 2
    /// treats this as "no paint" rather than falling back to the element's
    /// `color` (which is only the fallback for an *invalid color* value).
    NoPaint,
    None,
}

/// Convert a Servo [`AbsoluteColor`] into the model's [`SvgColor`] (sRGB u8s).
pub(crate) fn absolute_to_svg_color(absolute: &AbsoluteColor) -> SvgColor {
    let srgb = absolute.to_color_space(ColorSpace::Srgb);
    SvgColor::new_rgba(
        (srgb.components.0.clamp(0.0, 1.0) * 255.0) as u8,
        (srgb.components.1.clamp(0.0, 1.0) * 255.0) as u8,
        (srgb.components.2.clamp(0.0, 1.0) * 255.0) as u8,
        (srgb.alpha.clamp(0.0, 1.0) * 255.0) as u8,
    )
}

/// Convert an [`SvgColor`] back into a Servo [`AbsoluteColor`] (sRGB).
fn svg_color_to_absolute(color: &SvgColor) -> AbsoluteColor {
    AbsoluteColor::new(
        ColorSpace::Srgb,
        color.red as f32 / 255.0,
        color.green as f32 / 255.0,
        color.blue as f32 / 255.0,
        color.alpha as f32 / 255.0,
    )
}

fn resolve_svg_paint(svg_paint: &SVGPaint, current_color: &SvgColor) -> ResolvedPaint {
    match &svg_paint.kind {
        SVGPaintKind::Color(color) => {
            let absolute = color.resolve_to_absolute(&svg_color_to_absolute(current_color));
            ResolvedPaint::Color(absolute_to_svg_color(&absolute))
        },
        SVGPaintKind::None => ResolvedPaint::None,
        SVGPaintKind::PaintServer(url) => {
            let fragment = match url {
                style::url::ComputedUrl::Valid(u) => u.fragment().map(|s| s.to_owned()),
                style::url::ComputedUrl::Invalid(s) => {
                    let trimmed = s.trim_start_matches('#');
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                },
            };
            if let Some(fragment) = fragment {
                return ResolvedPaint::PaintServer(fragment);
            }
            // An empty/invalid paint server URL falls back to the paint value's
            // own fallback color, or to no paint when there is none.
            match &svg_paint.fallback {
                SVGPaintFallback::Color(color) => {
                    let absolute = color.resolve_to_absolute(&svg_color_to_absolute(current_color));
                    ResolvedPaint::Color(absolute_to_svg_color(&absolute))
                },
                _ => ResolvedPaint::NoPaint,
            }
        },
        _ => ResolvedPaint::None,
    }
}

// ======================= FromComputedValues impl: NodeStyle =======================

impl FromComputedValues for NodeStyle {
    fn from_computed_values(
        values: &style::properties::ComputedValues,
        current_color: &SvgColor,
    ) -> Option<Self> {
        let svg_visibility = match values.get_inherited_box().visibility {
            style::computed_values::visibility::T::Visible => Visibility::Visible,
            style::computed_values::visibility::T::Hidden |
            style::computed_values::visibility::T::Collapse => Visibility::Hidden,
        };
        let display = values.get_box().display;
        let svg_display = if display.outside() == stylo_box::DisplayOutside::None ||
            display.inside() == stylo_box::DisplayInside::None
        {
            Display::None
        } else {
            Display::Inline
        };

        let ve = values.get_svg().vector_effect;
        let vector_effect_hint = if ve.intersects(StyloVectorEffect::NON_SCALING_STROKE) {
            Some(VectorEffect::NonScalingStroke)
        } else {
            None
        };

        let clip_path_ref = match &values.get_svg().clip_path {
            ClipPath::Url(style::url::ComputedUrl::Valid(u)) => u.fragment().map(|s| s.to_owned()),
            ClipPath::Url(style::url::ComputedUrl::Invalid(s)) => {
                let trimmed = s.trim_start_matches('#');
                if !trimmed.is_empty() {
                    Some(trimmed.to_owned())
                } else {
                    None
                }
            },
            _ => None,
        };
        let mask_ref = values
            .get_svg()
            .mask_image
            .0
            .first()
            .and_then(|img| match img {
                ComputedImage::Url(style::url::ComputedUrl::Valid(u)) => {
                    u.fragment().map(|s| s.to_owned())
                },
                ComputedImage::Url(style::url::ComputedUrl::Invalid(s)) => {
                    let trimmed = s.trim_start_matches('#');
                    if !trimmed.is_empty() {
                        Some(trimmed.to_owned())
                    } else {
                        None
                    }
                },
                _ => None,
            });
        let clip_path = clip_path_ref.map(|id| DefRef::Ref(Id::new(id)));
        let mask = mask_ref.map(|id| DefRef::Ref(Id::new(id)));
        let basic_shape_clip = basic_shape_clip_from_computed(&values.get_svg().clip_path);
        let sr = values.get_inherited_svg().shape_rendering;
        let shape_rendering_hint = match sr {
            style::computed_values::shape_rendering::T::Optimizespeed => {
                Some(ShapeRendering::OptimizeSpeed)
            },
            style::computed_values::shape_rendering::T::Crispedges => {
                Some(ShapeRendering::CrispEdges)
            },
            style::computed_values::shape_rendering::T::Geometricprecision => {
                Some(ShapeRendering::GeometricPrecision)
            },
            _ => None,
        };

        Some(NodeStyle {
            visibility: svg_visibility,
            display: svg_display,
            fill: FillParams::from_computed_values(values, current_color),
            stroke: StrokeParams::from_computed_values(values, current_color),
            // `clip-rule` is Gecko-only in Stylo, so it is never populated here;
            // `apply_clip_rule_attr` layers the raw attribute on afterwards.
            clip_rule: FillRule::NonZero,
            render_hints: Some(RenderHints {
                vector_effect: vector_effect_hint,
                shape_rendering: shape_rendering_hint,
                color_rendering: None,
                color_interpolation: None,
                paint_order: None,
                text_rendering: None,
                image_rendering: None,
            }),
            clip_path,
            mask,
            basic_shape_clip,
            filter: None,
            opacity: Opacity::new(values.get_effects().opacity),
            markers: None,
            pointer_events: match values.get_inherited_ui().pointer_events {
                style::computed_values::pointer_events::T::None => PointerEvents::None,
                _ => PointerEvents::VisiblePainted,
            },
        })
    }
}

/// Apply the raw `pointer-events` presentation attribute / inline style.
///
/// Stylo only understands `auto` and `none`; the remaining SVG keywords
/// (`visibleFill`, `visibleStroke`, `fill`, `stroke`, `painted`, `all`,
/// `bounding-box`) are read here so the hit tester can honor them. Values
/// coming from stylesheets are not supported until Stylo parses them.
fn apply_pointer_events_attr(element: &ServoLayoutElement, style: &mut NodeStyle) {
    let style_attr = get_attr(element, "style");
    let Some(value) = get_attr(element, "pointer-events").or_else(|| {
        style_attr
            .as_ref()
            .and_then(|s| parse_inline_style_prop(s, "pointer-events"))
    }) else {
        return;
    };
    if let Some(pointer_events) = parse_pointer_events_value(value.trim()) {
        style.pointer_events = pointer_events;
    }
}

/// Parse a `pointer-events` keyword (ASCII case-insensitive, per CSS).
fn parse_pointer_events_value(value: &str) -> Option<PointerEvents> {
    Some(match value.to_ascii_lowercase().as_str() {
        "none" => PointerEvents::None,
        "auto" | "visiblepainted" => PointerEvents::VisiblePainted,
        "visiblefill" => PointerEvents::VisibleFill,
        "visiblestroke" => PointerEvents::VisibleStroke,
        "visible" => PointerEvents::Visible,
        "painted" => PointerEvents::Painted,
        "fill" => PointerEvents::Fill,
        "stroke" => PointerEvents::Stroke,
        "all" => PointerEvents::All,
        "bounding-box" => PointerEvents::BoundingBox,
        _ => return None,
    })
}

// ======================= Render Hints from DOM =======================

fn apply_render_hints_from_attrs(element: &ServoLayoutElement, style: &mut NodeStyle) {
    let hints = style.render_hints.get_or_insert_with(|| RenderHints {
        vector_effect: None,
        shape_rendering: None,
        color_rendering: None,
        color_interpolation: None,
        text_rendering: None,
        image_rendering: None,
        paint_order: None,
    });
    if let Some(val) = get_attr(element, "color-rendering") {
        hints.color_rendering = match val.trim() {
            "optimizeSpeed" => Some(ColorRendering::OptimizeSpeed),
            "optimizeQuality" => Some(ColorRendering::OptimizeQuality),
            _ => None,
        };
    }
    if let Some(val) = get_attr(element, "color-interpolation") {
        hints.color_interpolation = match val.trim() {
            "linearRGB" => Some(ColorInterpolation::LinearRGB),
            "sRGB" => Some(ColorInterpolation::Srgb),
            _ => None,
        };
    }
    if let Some(val) = get_attr(element, "paint-order") {
        hints.paint_order = parse_paint_order(val.trim());
    }
}

/// Read the `clip-rule` presentation attribute (`nonzero` / `evenodd`) and
/// store it on the style. `clip-rule` is a Gecko-only longhand in Stylo, so it
/// is never present in the computed values on Servo — read the raw attribute /
/// inline style directly (inline style wins, matching the cascade).
fn apply_clip_rule_attr(element: &ServoLayoutElement, style: &mut NodeStyle) {
    let style_attr = get_attr(element, "style");
    let value = get_attr(element, "clip-rule").or_else(|| {
        style_attr
            .as_ref()
            .and_then(|s| parse_inline_style_prop(s, "clip-rule"))
    });
    if let Some(v) = value {
        style.clip_rule = match v.trim() {
            "evenodd" | "even-odd" => FillRule::EvenOdd,
            _ => FillRule::NonZero,
        };
    }
}

// ======================= Main Style Construction =======================

pub(crate) fn build_style(
    node: ServoLayoutNode,
    context: &LayoutContext,
    css_rules: &CssClassRules,
    inherited: Option<&NodeStyle>,
    inherited_color: Option<SvgColor>,
    view_width: f32,
    view_height: f32,
) -> (NodeStyle, Vec<TransformOp>, SvgColor) {
    let Some(element) = node.as_element() else {
        return (NodeStyle::default(), Vec::new(), SvgColor::black());
    };
    // When Stylo resolved this element's style, its `fill`/`stroke`/`opacity`/
    // `visibility`/`display` presentation attributes are already synthesized
    // into the computed values (see `SVGElement::synthesize_presentational_hints`)
    // with correct cascade precedence — inline style and class rules already
    // beat the attributes. Re-applying them below would invert that precedence.
    let stylo_resolved = element.style_data().is_some();
    let computed = stylo_resolved.then(|| node.style(&context.style_context));
    let computed_color = computed
        .as_ref()
        .map(|computed| absolute_to_svg_color(&computed.slow_clone_color()))
        .unwrap_or_else(SvgColor::black);

    // Effective `color` for `currentColor` resolution. Stylo already resolves
    // the CSS `color` property (inline style, class rules, HTML ancestry), but
    // it does NOT synthesize the SVG `color` presentation attribute, so we
    // layer that on here: inline `style="color:…"` wins over the attribute,
    // the attribute wins over the inherited value, otherwise the inherited
    // effective color (threaded down the tree) or the computed color applies.
    let fallback = inherited_color.unwrap_or(computed_color);
    let current_color = if has_inline_color(&element) {
        computed_color
    } else if let Some(attr) = get_attr(&element, "color") {
        parse_css_color_or_current(&attr, &fallback).unwrap_or(fallback)
    } else {
        fallback
    };

    let (mut style, css_transform) = match computed.as_ref() {
        Some(computed) => (
            NodeStyle::from_computed_values(computed, &current_color).unwrap_or_default(),
            css_transform_from_computed(computed, view_width, view_height),
        ),
        None => (NodeStyle::default(), Vec::new()),
    };

    let attr_ops = parse_transform_str(&get_attr(&element, "transform").unwrap_or_default());
    let transforms: Vec<TransformOp> = [css_transform, attr_ops].concat();
    apply_css_class_rules(&element, css_rules, &mut style, &current_color);
    apply_presentation_attrs(&element, &mut style, &current_color, stylo_resolved);
    apply_pointer_events_attr(&element, &mut style);
    if stylo_resolved {
        correct_invalid_stroke_width(&element, &mut style);
    }
    correct_dash_offset_phase(&element, &mut style);
    apply_render_hints_from_attrs(&element, &mut style);
    apply_clip_rule_attr(&element, &mut style);
    if let Some(inherited) = inherited {
        apply_use_inheritance(&element, &mut style, inherited);
    }
    (style, transforms, current_color)
}

/// Whether an element sets the `color` property via its inline `style`, so its
/// computed value (already resolved by Stylo) should beat any `color`
/// presentation attribute.
fn has_inline_color(element: &ServoLayoutElement) -> bool {
    get_attr(element, "style")
        .as_ref()
        .map(|s| parse_inline_style_prop(s, "color").is_some())
        .unwrap_or(false)
}

/// Whether an element explicitly sets a presentation attribute (or the same
/// property via its inline `style`), so it should NOT be overridden by an
/// inherited value from a referencing `<use>` element.
fn has_presentation_attr(element: &ServoLayoutElement, name: &str) -> bool {
    if get_attr(element, name).is_some() {
        return true;
    }
    get_attr(element, "style")
        .as_ref()
        .map(|s| parse_inline_style_prop(s, name).is_some())
        .unwrap_or(false)
}

/// Merge inherited presentation properties from a referencing `<use>` element
/// into a cloned shadow-content element's style.
///
/// SVG presentation attributes on `<use>` (`fill`, `stroke`, `stroke-width`,
/// `opacity`, …) are *inherited* by the referenced content per the SVG spec:
/// they act as the parent style for the shadow tree. The referenced element's
/// own explicit attributes always win; only properties the element does not
/// set itself fall back to the `<use>` value. This mirrors CSS inheritance
/// across the `<use>` shadow boundary, which Stylo cannot see because the
/// referenced content lives under `<defs>`, not under `<use>`.
fn apply_use_inheritance(
    element: &ServoLayoutElement,
    style: &mut NodeStyle,
    inherited: &NodeStyle,
) {
    // fill — inherit the whole FillParams when the element sets no `fill` at
    // all (fill-opacity/fill-rule are rarely split from fill in practice).
    if !has_presentation_attr(element, "fill") {
        style.fill = inherited.fill.clone();
    }

    // stroke — inherit color + sub-properties together when `stroke` is unset.
    if !has_presentation_attr(element, "stroke") {
        style.stroke = inherited.stroke.clone();
    } else if let (Some(own), Some(inh)) = (&mut style.stroke, &inherited.stroke) {
        // The element sets its own `stroke` color; the sub-properties
        // (width, cap, join, …) still inherit individually.
        if !has_presentation_attr(element, "stroke-width") {
            own.width = inh.width;
        }
        if !has_presentation_attr(element, "stroke-opacity") {
            own.opacity = inh.opacity;
        }
        if !has_presentation_attr(element, "stroke-linecap") {
            own.line_cap = inh.line_cap;
        }
        if !has_presentation_attr(element, "stroke-linejoin") {
            own.line_join = inh.line_join;
        }
        if !has_presentation_attr(element, "stroke-miterlimit") {
            own.miter_limit = inh.miter_limit;
        }
        if !has_presentation_attr(element, "stroke-dasharray") {
            own.dash_array = inh.dash_array.clone();
        }
        if !has_presentation_attr(element, "stroke-dashoffset") {
            own.dash_offset = inh.dash_offset;
        }
    }

    // Element-level `opacity` is deliberately NOT inherited here. Unlike
    // `fill`/`stroke`/`visibility`, CSS `opacity` is a non-inherited property
    // whose effect on a `<use>` is group compositing over the expanded shadow
    // content — not a per-leaf value. The render traversal threads the `<use>`
    // element's own opacity down as a group opacity, so propagating it into the
    // shadow leaves here would double-apply it.

    // Visibility.
    if !has_presentation_attr(element, "visibility") {
        style.visibility = inherited.visibility;
    }
}

fn apply_presentation_attrs(
    element: &ServoLayoutElement,
    style: &mut NodeStyle,
    current_color: &SvgColor,
    stylo_resolved: bool,
) {
    // `fill`/`stroke`/`opacity`/`visibility`/`display` presentation attributes
    // are synthesized into the computed style by Stylo (see
    // `SVGElement::synthesize_presentational_hints`), so when Stylo resolved
    // this element they are *already* applied with correct cascade precedence
    // (inline style and class rules beat the attributes). Only apply them
    // manually here for elements Stylo did not style — re-reading the raw
    // attribute over a Stylo-resolved style would invert the cascade.
    if !stylo_resolved {
        apply_stroke_presentation_attrs(element, style, current_color);
        apply_fill_presentation_attrs(element, style, current_color);

        let style_attr = get_attr(element, "style");
        let read_attr_or_inline = |name: &str| -> Option<String> {
            get_attr(element, name).or_else(|| {
                style_attr
                    .as_ref()
                    .and_then(|s| parse_inline_style_prop(s, name))
            })
        };
        // visibility
        if let Some(v) = read_attr_or_inline("visibility") {
            match v.trim() {
                "hidden" | "collapse" => style.visibility = Visibility::Hidden,
                _ => {},
            }
        }
        // opacity
        if let Some(v) = read_attr_or_inline("opacity") {
            if let Ok(op) = v.parse::<f32>() {
                style.opacity = Opacity::new(op);
            }
        }
        // display
        if let Some(v) = read_attr_or_inline("display") {
            if v.trim().eq_ignore_ascii_case("none") {
                style.display = Display::None;
            }
        }
    }

    // `marker-*` is not synthesized by Stylo, and `filter` cannot round-trip
    // through Servo's `Filter` computed type (its URL parameter is
    // `Impossible`), so both are always applied manually.
    apply_marker_presentation_attrs(element, style);
    apply_filter_attribute(&element, style);
}
