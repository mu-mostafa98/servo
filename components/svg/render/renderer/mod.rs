/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Shape renderers — convert SVG shapes into WebRender display list commands.
//!
//! Each shape in [`crate::model::element::shape`] implements the [`Render`] trait, which
//! produces the corresponding [`webrender_api::DisplayListBuilder`] commands.
//! The [`crate::render::traversal`] module calls [`Render::render`] during SVG tree
//! traversal — there is no central dispatch match to maintain.
//!
//! # Module Map
//!
//! | Module | Role |
//! |--------|------|
//! | [`render_trait`] | [`Render`] trait, [`RenderContext`], shape dispatch |
//! | [`util`] | Color conversion, clip chain utilities, hint resolution |
//! | [`rect`], [`circle`], [`ellipse`], [`line`], [`polyline`], [`polygon`], [`path`] | Per-shape [`Render`] implementations |
//! | [`fill`] | Fill painting (solid/gradient/pattern) |
//! | [`stroke`] | Stroke painting (solid/gradient, dashes, caps/joins) |
//! | [`gradient`] | Gradient geometry resolution + native gradient emission |
//! | [`pattern`] | Pattern tile rendering |
//! | [`image`] | `<image>` rendering |
//! | [`text`] | `<text>`/`<tspan>` rendering |
//! | [`transform`] | Transform-op → matrix conversion |

pub(crate) mod circle;
pub(crate) mod ellipse;
pub(crate) mod fill;
pub(crate) mod gradient;
pub(crate) mod image;
pub(crate) mod line;
pub(crate) mod path;
pub(crate) mod pattern;
pub(crate) mod polygon;
pub(crate) mod polyline;
pub(crate) mod rect;
pub(crate) mod render_trait;
pub(crate) mod stroke;
pub(crate) mod text;
pub(crate) mod transform;
pub(crate) mod util;

// Re-export the public API so existing imports stay working.
pub(crate) use render_trait::{MAX_PAINT_SERVER_DEPTH, Render, RenderContext};
pub(crate) use util::{
    ZERO_LENGTH_EPSILON, clip_chain_option, color_interpolation, color_interpolation_of_style,
    crisp_edges, effective_stroke_width, effective_stroke_widths, fill_rule, make_common_props,
    non_scaling_stroke, non_scaling_stroke_style, paint_order_stroke_before_fill,
    shape_rendering_value, to_colorf, vello_render_settings,
};
