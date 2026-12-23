/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Rendering for SVG `<ellipse>`.

use crate::model::element::shape::Ellipse;
use crate::render::renderer::{Render, RenderContext};

/// Renders an SVG `<ellipse>`.
impl Render for Ellipse {
    fn render(&self, ctx: &mut RenderContext) {
        let Some(rect) = self.to_rect() else {
            return;
        };
        rect.render(ctx);
    }
}
