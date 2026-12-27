/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG elements — every kind of node that can appear in the render tree.

pub mod image;
pub mod shape;
pub mod text;

pub use self::image::SvgImage;
pub use self::shape::{Circle, Ellipse, Line, Path, Polygon, Polyline, Rectangle, Shape};
pub use self::text::{DominantBaseline, LengthAdjust, ShapedGlyph, TextAnchor, TextSpan};
use std::sync::Arc;

use crate::model::document::SvgViewport;
use crate::model::style::NodeStyle;
use crate::model::transform::TransformOp;
use crate::model::units::Id;
use malloc_size_of_derive::MallocSizeOf;

/// A single node in the SVG render tree.
#[derive(Debug, MallocSizeOf)]
pub struct SvgNode {
    pub id: Option<Id>,
    pub tag: SvgTag,
    pub style: NodeStyle,
    /// SVG transforms applied to this node (CSS transform + `transform` attribute).
    pub transforms: Vec<TransformOp>,
    /// Nested `<svg>` viewport (viewBox + x/y/width/height + preserveAspectRatio).
    pub viewport: Option<SvgViewport>,
    /// Child nodes, `Arc`-shared so clean subtrees can be reused across incremental reflows by the layout-thread subtree cache.
    #[conditional_malloc_size_of]
    pub children: Vec<Arc<SvgNode>>,
    /// The DOM node this render node was built from, as a raw `usize` address (`OpaqueNode.0`).
    pub source_node: Option<usize>,
}

/// Maximum render-tree depth traversed by recursive passes (matching the parser limit).
pub const MAX_SVG_TREE_DEPTH: usize = 512;

impl SvgNode {
    /// Deep-clone this node and all descendants, duplicating every `Arc<SvgNode>` child.
    pub fn deep_clone(&self) -> SvgNode {
        self.deep_clone_at_depth(0)
    }

    /// Clone this node only, sharing its child `Arc`s.
    pub fn shallow_clone(&self) -> SvgNode {
        SvgNode {
            id: self.id.clone(),
            tag: self.tag.clone(),
            style: self.style.clone(),
            transforms: self.transforms.clone(),
            viewport: self.viewport.clone(),
            children: self.children.clone(),
            source_node: self.source_node,
        }
    }

    /// Deep-clone with an existing traversal depth; stops cloning subtrees once
    /// [`MAX_SVG_TREE_DEPTH`] is reached and keeps shared `Arc` children instead.
    pub fn deep_clone_at_depth(&self, depth: usize) -> SvgNode {
        let mut budget = usize::MAX;
        self.try_deep_clone_at_depth(depth, &mut budget)
            .unwrap_or_else(|| self.shallow_clone())
    }

    /// Deep-clone while charging each cloned node against `budget`; returns `None`
    /// when the budget is exhausted so callers can bound total cloning work.
    pub fn try_deep_clone_at_depth(&self, depth: usize, budget: &mut usize) -> Option<SvgNode> {
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        if depth >= MAX_SVG_TREE_DEPTH {
            return Some(self.shallow_clone());
        }
        let mut children = Vec::with_capacity(self.children.len());
        for child in &self.children {
            children.push(Arc::new(child.try_deep_clone_at_depth(depth + 1, budget)?));
        }
        Some(SvgNode {
            id: self.id.clone(),
            tag: self.tag.clone(),
            style: self.style.clone(),
            transforms: self.transforms.clone(),
            viewport: self.viewport.clone(),
            children,
            source_node: self.source_node,
        })
    }
}

/// The kind of content an [`SvgNode`] carries.
#[derive(Debug, Clone, MallocSizeOf)]
pub enum SvgTag {
    Shape(Shape),
    Text(TextSpan),
    Image(SvgImage),
    Container(Container),
}

impl From<Shape> for SvgTag {
    fn from(shape: Shape) -> Self {
        SvgTag::Shape(shape)
    }
}

impl From<Container> for SvgTag {
    fn from(container: Container) -> Self {
        SvgTag::Container(container)
    }
}

/// A container element — a node whose children form an ordered group.
#[derive(Debug, Clone, Copy, MallocSizeOf)]
pub enum Container {
    Group,
    Svg,
    /// `<defs>` — definitions container whose children are not rendered directly.
    Defs,
    /// `<use>` — references another element by its `#id`.
    Use,
    /// `<switch>` — a conditional container that renders the first child whose `requiredExtensions` / `systemLanguage` tests pass (§5.7).
    Switch,
    /// `<symbol>` — a re-usable viewBox'd container referenced by `<use>`.
    Symbol,
    /// `<text>` — a logical text element whose children are the inline `<tspan>`/bare-text runs of the line.
    Text,
}


/// Traversal decision for the visitor pattern.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VisitDecision {
    /// Continue traversal into children.
    Continue,
    /// Skip children but continue traversal at the parent's next sibling.
    SkipChildren,
    /// Stop all traversal entirely.
    Stop,
}

/// Visitor for read-only operations on the render tree.
pub trait SvgTreeVisitor {
    /// Called for each node. Return `VisitDecision` to control traversal.
    fn visit_node(&mut self, node: &SvgNode) -> VisitDecision;
}

/// Visitor for mutation operations on the render tree.
pub trait SvgTreeVisitorMut {
    /// Called for each node with mutable access. Return `VisitDecision` to control traversal.
    fn visit_node_mut(&mut self, node: &mut SvgNode) -> VisitDecision;
}

impl SvgNode {
    /// Accept a read-only visitor, traversing the tree in pre-order.
    pub fn accept(&self, visitor: &mut dyn SvgTreeVisitor) {
        let decision = visitor.visit_node(self);
        match decision {
            VisitDecision::Continue => {
                for child in &self.children {
                    child.accept(visitor);
                }
            },
            VisitDecision::SkipChildren => {},
            VisitDecision::Stop => (),
        }
    }

    /// Accept a mutable visitor, traversing the tree in pre-order.
    pub fn accept_mut(&mut self, visitor: &mut dyn SvgTreeVisitorMut) {
        let decision = visitor.visit_node_mut(self);
        match decision {
            VisitDecision::Continue => {
                for child in &mut self.children {
                    Arc::get_mut(child)
                        .expect("mutable traversal requires uniquely owned subtrees")
                        .accept_mut(visitor);
                }
            },
            VisitDecision::SkipChildren => {},
            VisitDecision::Stop => (),
        }
    }
}
