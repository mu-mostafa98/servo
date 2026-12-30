/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Child/`<use>`/`<switch>` resolution for the SVG builder.

use std::collections::HashSet;
use std::sync::Arc;

use html5ever::{LocalName, local_name};
use layout_api::{LayoutElement, LayoutNode};
use script::layout_dom::{ServoLayoutElement, ServoLayoutNode};
use servo_svg::document::{SvgViewport, ViewportInfo};
use servo_svg::element::{Container, MAX_SVG_TREE_DEPTH, SvgNode, SvgTag};
use servo_svg::style::NodeStyle;
use servo_svg::transform::TransformOp;
use servo_svg::units::Length;
use svgtypes::Color as SvgColor;
use web_atoms::ns;

use super::{CrossRef, SvgTreeBuilder};
use crate::svg::CrossRefFingerprint;
use crate::svg::primitives::attrs::{get_attr, parse_length_value};
use crate::svg::primitives::viewport::{extract_viewbox, parse_aspect_ratio};

/// Mutable expansion state threaded through the recursive tree build.
#[derive(Default)]
pub(crate) struct ResolveState {
    /// DFS path-set: ids currently being resolved, to detect reference cycles.
    pub(crate) resolving: HashSet<String>,
    /// Current `<use>` reference-nesting depth — a guard against a deep acyclic chain of distinct references (which the cycle guard never trips on).
    pub(crate) use_depth: usize,
    /// Build-work budget consumed so far — a generous global cap on the total number of nodes materialized, which bounds exponential fan-out and other ...
    pub(crate) nodes: usize,
    /// Current recursive `build_render_node` depth.
    pub(crate) build_depth: usize,
}

/// Maximum nested `<use>` reference depth before expansion is cut off.
pub(crate) const MAX_USE_DEPTH: usize = 64;

/// Maximum total render nodes materialized per build.
pub(crate) const MAX_TOTAL_NODES: usize = 1_000_000;

/// Resolve children for a render node.
pub(crate) fn resolve_children<'dom>(
    node: ServoLayoutNode<'dom>,
    tag: &SvgTag,
    root_node: ServoLayoutNode<'dom>,
    builder: &SvgTreeBuilder<'dom, '_>,
    state: &mut ResolveState,
    node_style: &NodeStyle,
    node_color: &SvgColor,
    in_shadow: bool,
    vw: f32,
    vh: f32,
) -> (Vec<Arc<SvgNode>>, CrossRef) {
    if let SvgTag::Container(Container::Use) = tag {
        resolve_use_children(
            node, root_node, builder, state, node_style, node_color, vw, vh,
        )
    } else if let SvgTag::Container(Container::Switch) = tag {
        resolve_switch_children(
            node, root_node, builder, state, node_style, node_color, in_shadow, vw, vh,
        )
    } else {
        // Manual inheritance only applies inside a `<use>` shadow tree; for normal content Stylo already resolves inherited properties along the real DOM ...
        let child_inherited = if in_shadow { Some(node_style) } else { None };
        let mut cross_ref = CrossRef::None;
        let children = node
            .dom_children()
            .filter_map(|child| {
                builder
                    .build_render_node(
                        child,
                        root_node,
                        state,
                        child_inherited,
                        Some(*node_color),
                        vw,
                        vh,
                    )
                    .map(|(subtree, child_cross_ref)| {
                        if !matches!(child_cross_ref, CrossRef::None) {
                            cross_ref = CrossRef::Complex;
                        }
                        subtree
                    })
            })
            .collect();
        (children, cross_ref)
    }
}

/// Resolve children for a `<switch>` element (§5.7.2).
fn resolve_switch_children<'dom>(
    node: ServoLayoutNode<'dom>,
    root_node: ServoLayoutNode<'dom>,
    builder: &SvgTreeBuilder<'dom, '_>,
    state: &mut ResolveState,
    node_style: &NodeStyle,
    node_color: &SvgColor,
    in_shadow: bool,
    vw: f32,
    vh: f32,
) -> (Vec<Arc<SvgNode>>, CrossRef) {
    // Manual inheritance only applies inside a `<use>` shadow tree; otherwise Stylo already resolved inherited properties along the real DOM ancestry.
    let child_inherited = if in_shadow { Some(node_style) } else { None };
    for child in node.dom_children() {
        if let Some((built, child_cross_ref)) = builder.build_render_node(
            child,
            root_node,
            state,
            child_inherited,
            Some(*node_color),
            vw,
            vh,
        ) {
            let cross_ref = if matches!(child_cross_ref, CrossRef::None) {
                CrossRef::None
            } else {
                CrossRef::Complex
            };
            return (vec![built], cross_ref);
        }
    }
    (vec![], CrossRef::None)
}

/// Resolve children for a `<use>` element (§5.6).
fn resolve_use_children<'dom>(
    node: ServoLayoutNode<'dom>,
    root_node: ServoLayoutNode<'dom>,
    builder: &SvgTreeBuilder<'dom, '_>,
    state: &mut ResolveState,
    use_style: &NodeStyle,
    use_color: &SvgColor,
    vw: f32,
    vh: f32,
) -> (Vec<Arc<SvgNode>>, CrossRef) {
    let element = node.as_element().unwrap();
    // Instances rendered by this `<use>` are retargeted to it, so pointer events inside the instance target the authored `<use>` element (not the ...
    let use_source = node.opaque().0;

    let ref_id = element
        .attribute_as_str(&ns!(), &local_name!("href"))
        .or_else(|| element.attribute_as_str(&ns!(xlink), &local_name!("href")))
        .and_then(|h| {
            let t = h.trim_start_matches('#');
            if t.is_empty() {
                None
            } else {
                Some(t.to_owned())
            }
        });

    let Some(ref_id) = ref_id else {
        return (vec![], CrossRef::None);
    };
    if state.resolving.contains(&ref_id) {
        return (vec![], CrossRef::Complex);
    }

    // Parse `x`/`y`/`width`/`height` — percentages resolve against the current viewport (`x`/`width` against width, `y`/`height` against height).
    let parse_coord = |attr: &str, reference: f32| -> Option<f32> {
        element
            .attribute_as_str(&ns!(), &LocalName::from(attr))
            .and_then(|v| parse_length_value(v, 16.0, reference))
    };
    let use_x = parse_coord("x", vw);
    let use_y = parse_coord("y", vh);
    let use_width = parse_coord("width", vw);
    let use_height = parse_coord("height", vh);

    // §5.6.3: a negative `width`/`height` on `<use>` is an error (render nothing); a value of zero disables rendering of the instantiated content.
    if use_width.is_some_and(|w| w < 0.0) || use_height.is_some_and(|h| h < 0.0) {
        return (vec![], CrossRef::Complex);
    }
    if use_width.is_some_and(|w| w == 0.0) || use_height.is_some_and(|h| h == 0.0) {
        return (vec![], CrossRef::Complex);
    }

    // §5.6: bound `<use>` expansion.
    if state.use_depth >= MAX_USE_DEPTH {
        return (vec![], CrossRef::Complex);
    }
    state.use_depth += 1;

    state.resolving.insert(ref_id.clone());

    let offset = (use_x, use_y);

    let target = builder.element_ids.get(&ref_id).copied();
    let target_element = target.as_ref().and_then(|n| n.as_element());

    // The referenced element's viewport attributes, used when the target is a `<symbol>` or nested `<svg>` whose viewport geometry the `<use>` may override ...
    let parse_len = |e: &ServoLayoutElement, name: &str, reference: f32| -> Option<f32> {
        get_attr(e, name).and_then(|s| parse_length_value(&s, 16.0, reference))
    };
    let sym_view_box = target_element
        .and_then(|e| get_attr(&e, "viewBox"))
        .as_deref()
        .and_then(extract_viewbox);
    let sym_aspect_ratio = target_element
        .and_then(|e| get_attr(&e, "preserveAspectRatio"))
        .as_deref()
        .map(parse_aspect_ratio);
    let sym_x = target_element.and_then(|e| parse_len(&e, "x", vw));
    let sym_y = target_element.and_then(|e| parse_len(&e, "y", vh));
    let sym_width = target_element.and_then(|e| parse_len(&e, "width", vw));
    let sym_height = target_element.and_then(|e| parse_len(&e, "height", vh));

    let target_build = target.and_then(|t| {
        builder.build_render_node(
            t,
            root_node,
            state,
            Some(use_style),
            Some(*use_color),
            vw,
            vh,
        )
    });

    // A `<use>` whose target is itself cross-reference-free can be cached: the target's version + style fingerprint when the `<use>` needs rebuilding.
    let cross_ref = match (&target, &target_build) {
        (None, _) => CrossRef::None,
        (Some(target_node), Some((_, CrossRef::None))) => CrossRef::Simple(CrossRefFingerprint {
            version: target_node.inclusive_descendants_version(),
            style: builder.computed_style(*target_node),
        }),
        _ => CrossRef::Complex,
    };

    let result = target_build
        .map(|(target_node, _cross_ref)| {
            // Shadow content is normally freshly built; if another Arc reference exists, clone within the shared node budget instead of panicking.
            let target_node = match Arc::try_unwrap(target_node) {
                Ok(node) => node,
                Err(shared) => {
                    let Some(cloned) = clone_node_budgeted(&shared, 0, state) else {
                        return Vec::new();
                    };
                    cloned
                },
            };

            // Shared helper: apply `<use>` x/y offset as a translate transform.
            let apply_offset = |node: &mut SvgNode| {
                let dx = offset.0.unwrap_or(0.0);
                let dy = offset.1.unwrap_or(0.0);
                if dx != 0.0 || dy != 0.0 {
                    node.transforms.insert(0, TransformOp::Translate(dx, dy));
                }
            };

            let is_symbol = matches!(&target_node.tag, SvgTag::Container(Container::Symbol));
            let is_svg = matches!(&target_node.tag, SvgTag::Container(Container::Svg));

            // `<symbol>` is never rendered directly.
            if is_symbol {
                let has_geometry = sym_view_box.is_some() ||
                    sym_x.is_some() ||
                    sym_y.is_some() ||
                    sym_width.is_some() ||
                    sym_height.is_some() ||
                    use_width.is_some() ||
                    use_height.is_some();
                if has_geometry {
                    let width = use_width
                        .or(sym_width)
                        .or_else(|| sym_view_box.map(|vb| vb.width.get()))
                        .unwrap_or(vw);
                    let height = use_height
                        .or(sym_height)
                        .or_else(|| sym_view_box.map(|vb| vb.height.get()))
                        .unwrap_or(vh);
                    let mut wrapper = SvgNode {
                        id: target_node.id,
                        tag: SvgTag::Container(Container::Group),
                        style: target_node.style,
                        transforms: Vec::new(),
                        viewport: Some(SvgViewport {
                            x: Length::new(use_x.or(sym_x).unwrap_or(0.0)),
                            y: Length::new(use_y.or(sym_y).unwrap_or(0.0)),
                            viewport: ViewportInfo {
                                width: Length::new(width),
                                height: Length::new(height),
                                view_box: sym_view_box,
                                overflow_visible: false,
                                aspect_ratio: sym_aspect_ratio,
                            },
                        }),
                        children: target_node.children,
                        source_node: Some(use_source),
                    };
                    retarget_shadow_sources_children(&mut wrapper.children, use_source, state);
                    return vec![Arc::new(wrapper)];
                }

                // No viewBox and no geometry — unwrap the children with the x/y offset applied.
                let mut children = target_node.children;
                let mut index = 0;
                while index < children.len() {
                    if Arc::get_mut(&mut children[index]).is_none() {
                        let Some(mut cloned) = clone_node_budgeted(&children[index], 1, state)
                        else {
                            children.remove(index);
                            continue;
                        };
                        apply_offset(&mut cloned);
                        retarget_shadow_sources_at_depth(&mut cloned, use_source, 1, state);
                        children[index] = Arc::new(cloned);
                    } else if let Some(child) = Arc::get_mut(&mut children[index]) {
                        apply_offset(child);
                        retarget_shadow_sources_at_depth(child, use_source, 1, state);
                    }
                    index += 1;
                }
                return children;
            }

            let mut cloned = target_node;
            retarget_shadow_sources(&mut cloned, use_source, state);
            // §5.6.2: for a referenced nested `<svg>`, the `<use>` element's `width`/`height` override the `<svg>` element's.
            if is_svg {
                if let Some(vp) = cloned.viewport.as_mut() {
                    if let Some(w) = use_width {
                        vp.viewport.width = Length::new(w);
                    }
                    if let Some(h) = use_height {
                        vp.viewport.height = Length::new(h);
                    }
                }
            }
            apply_offset(&mut cloned);
            vec![Arc::new(cloned)]
        })
        .unwrap_or_default();

    state.use_depth -= 1;
    state.resolving.remove(&ref_id);
    (result, cross_ref)
}

/// Clone a node within the shared total-node budget.
fn clone_node_budgeted(node: &SvgNode, depth: usize, state: &mut ResolveState) -> Option<SvgNode> {
    let available = MAX_TOTAL_NODES.saturating_sub(state.nodes);
    let mut budget = available;
    let cloned = node.try_deep_clone_at_depth(depth, &mut budget);
    state.nodes = state.nodes.saturating_add(available - budget);
    cloned
}

/// Retarget every node in a `<use>` shadow tree to the `<use>` element.
fn retarget_shadow_sources(node: &mut SvgNode, source: usize, state: &mut ResolveState) {
    retarget_shadow_sources_at_depth(node, source, 0, state);
}

fn retarget_shadow_sources_at_depth(
    node: &mut SvgNode,
    source: usize,
    depth: usize,
    state: &mut ResolveState,
) {
    node.source_node = Some(source);
    if depth >= MAX_SVG_TREE_DEPTH {
        return;
    }
    retarget_shadow_sources_children_at_depth(&mut node.children, source, depth + 1, state);
}

fn retarget_shadow_sources_children(
    children: &mut Vec<Arc<SvgNode>>,
    source: usize,
    state: &mut ResolveState,
) {
    retarget_shadow_sources_children_at_depth(children, source, 1, state);
}

fn retarget_shadow_sources_children_at_depth(
    children: &mut Vec<Arc<SvgNode>>,
    source: usize,
    depth: usize,
    state: &mut ResolveState,
) {
    if depth >= MAX_SVG_TREE_DEPTH {
        return;
    }
    let mut index = 0;
    while index < children.len() {
        if Arc::get_mut(&mut children[index]).is_none() {
            let Some(mut cloned) = clone_node_budgeted(&children[index], depth, state) else {
                children.remove(index);
                continue;
            };
            retarget_shadow_sources_at_depth(&mut cloned, source, depth, state);
            children[index] = Arc::new(cloned);
        } else if let Some(child) = Arc::get_mut(&mut children[index]) {
            retarget_shadow_sources_at_depth(child, source, depth, state);
        }
        index += 1;
    }
}
