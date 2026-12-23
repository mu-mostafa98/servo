/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG paint servers — solid colors, gradients, and patterns.

use std::sync::Arc;

use svgtypes::Color as SvgColor;

use crate::model::document::{GradientDef, PatternDef};
use crate::model::units::Id;
use malloc_size_of_derive::MallocSizeOf;

/// A paint server reference — a solid color, a gradient, a pattern, a `url(#id)` reference, or a `context-fill`/`context-stroke` keyword.
#[derive(Debug, Clone, MallocSizeOf)]
pub enum PaintServer {
    /// Solid color fill/stroke.
    Solid(#[ignore_malloc_size_of = "svgtypes::Color has no heap allocation"] SvgColor),
    /// A resolved gradient definition (`url(#myGrad)`).
    Gradient(#[conditional_malloc_size_of] Arc<GradientDef>),
    /// A resolved pattern definition (`url(#myPattern)`).
    Pattern(#[conditional_malloc_size_of] Arc<PatternDef>),
    /// Transient `url(#id)` reference, with an optional fallback color used if the reference cannot be resolved.
    Ref {
        id: Id,
        #[ignore_malloc_size_of = "svgtypes::Color has no heap allocation"]
        fallback: Option<SvgColor>,
    },
    /// `context-fill`: inherit the fill paint from the referencing element's context (used by `<marker>`/`<use>`).
    ContextFill,
    /// `context-stroke`: like [`PaintServer::ContextFill`], but for the stroke.
    ContextStroke,
}
