/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Rendering half of the engine.

pub(crate) mod effects;
pub(crate) mod geometry;
pub(crate) mod hit_test;
pub(crate) mod renderer;
#[cfg(feature = "svg-skia")]
pub(crate) mod skia_backend;
pub(crate) mod tessellator;
pub(crate) mod traversal;

use crate::model::element::shape::Shape;
use crate::model::element::{Container, SvgImage, SvgNode, SvgTag, TextSpan};
use crate::model::resource::ResourceKey;
use crate::model::style::NodeStyle;

/// A renderable leaf of a clip/mask definition subtree: a shape, a text run, or an image.
#[derive(Clone, Copy)]
pub(crate) enum EffectLeaf<'a> {
    Shape(&'a Shape),
    Text(&'a TextSpan),
    Image(&'a SvgImage),
}

impl SvgNode {
    /// Flatten container groups and invoke `f(shape, style)` for every shape leaf under this node.
    pub(crate) fn for_each_shape_leaf<F>(&self, f: &mut F)
    where
        F: FnMut(&Shape, &NodeStyle),
    {
        match &self.tag {
            SvgTag::Shape(shape) => f(shape, &self.style),
            // `<defs>` content is never rendered directly — skip it.
            SvgTag::Container(Container::Defs) => {},
            _ => {
                for child in &self.children {
                    child.for_each_shape_leaf(f);
                }
            },
        }
    }

    /// Flatten container groups and invoke `f(leaf, style)` for every renderable leaf (shape, text run, image) under this node.
    pub(crate) fn for_each_effect_leaf<F>(&self, f: &mut F)
    where
        F: for<'a> FnMut(EffectLeaf<'a>, &'a NodeStyle),
    {
        match &self.tag {
            SvgTag::Shape(shape) => f(EffectLeaf::Shape(shape), &self.style),
            SvgTag::Text(span) => f(EffectLeaf::Text(span), &self.style),
            SvgTag::Image(img) => f(EffectLeaf::Image(img), &self.style),
            SvgTag::Container(Container::Defs) => {},
            _ => {
                for child in &self.children {
                    child.for_each_effect_leaf(f);
                }
            },
        }
    }
}

/// Reconstruct the WebRender image key from an opaque model [`ResourceKey`].
pub(crate) fn to_wr_image_key(key: ResourceKey) -> webrender_api::ImageKey {
    webrender_api::ImageKey(webrender_api::IdNamespace(key.namespace), key.id)
}

/// Reconstruct the WebRender font instance key from an opaque model [`ResourceKey`].
pub(crate) fn to_wr_font_key(key: ResourceKey) -> webrender_api::FontInstanceKey {
    webrender_api::FontInstanceKey(webrender_api::IdNamespace(key.namespace), key.id)
}
