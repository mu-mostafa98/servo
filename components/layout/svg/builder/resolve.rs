/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Child/`<use>`/`<switch>` resolution for the SVG builder.
//!
//! This module walks the DOM to build a render node's children, including
//! cloning `<use>`-referenced content and selecting `<switch>` branches.
//! Transient `PaintServer::Ref` / `DefRef::Ref` handles are left in the built
//! tree and resolved at render time (see `servo_svg::document::Defs`).

use std::collections::HashSet;
use std::sync::Arc;

use html5ever::{LocalName, local_name};
use layout_api::{LayoutElement, LayoutNode};
use script::layout_dom::{ServoLayoutElement, ServoLayoutNode};
use servo_svg::document::{SvgViewport, ViewportInfo};
use servo_svg::element::{Container, SvgNode, SvgTag};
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
///
/// Guards against pathological `<use>` graphs (§5.6) — deep acyclic chains
/// (stack overflow), exponential "billion laughs" fan-out, quadratic blow-up,
/// and command amplification — by bounding reference-nesting depth and total
/// node output (see README §9.2, issues #3–#6).
#[derive(Default)]
pub(crate) struct ResolveState {
    /// DFS path-set: ids currently being resolved, to detect reference cycles.
    pub(crate) resolving: HashSet<String>,
    /// Current `<use>` reference-nesting depth — a guard against a deep acyclic
    /// chain of distinct references (which the cycle guard never trips on).
    pub(crate) use_depth: usize,
    /// Build-work budget consumed so far — a generous global cap on the total
    /// number of nodes materialized, which bounds exponential fan-out and other
    /// output amplification.
    pub(crate) nodes: usize,
}

/// Maximum nested `<use>` reference depth before expansion is cut off. Deeper
/// chains are pathological; legitimate content rarely nests `<use>` beyond a
/// handful of levels.
pub(crate) const MAX_USE_DEPTH: usize = 64;

/// Maximum total render nodes materialized per build. Chosen high enough that
/// legitimate documents are unaffected (real-world SVGs number in the
/// thousands of elements), but low enough to terminate exponential `<use>`
/// blow-up well before memory is exhausted.
pub(crate) const MAX_TOTAL_NODES: usize = 1_000_000;

// ======================= Children Resolution =======================

/// Resolve children for a render node.
/// For `<use>`, clones the referenced element with x/y translation.
/// For all others, recursively builds children from DOM.
///
/// Returns the child list and the subtree's cross-reference state (see
/// [`CrossRef`]): `None` for a cross-reference-free subtree, `Simple` for a
/// single `<use>` whose target is cross-reference-free, or `Complex` otherwise.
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
        resolve_use_children(node, root_node, builder, state, node_style, node_color, vw, vh)
    } else if let SvgTag::Container(Container::Switch) = tag {
        resolve_switch_children(
            node, root_node, builder, state, node_style, node_color, in_shadow, vw, vh,
        )
    } else {
        // Manual inheritance only applies inside a `<use>` shadow tree; for
        // normal content Stylo already resolves inherited properties along the
        // real DOM ancestry. The effective `color` (which may come from an SVG
        // `color` presentation attribute Stylo does not see) is always threaded.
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
///
/// A `<switch>` renders the first of its children for which all conditional
/// processing attributes test true. Since a child whose tests fail is already
/// rejected by [`SvgTreeBuilder::build_render_node`] (returning `None`), this
/// simply builds children in document order and keeps the first one that
/// produces a render node. The `display`/`visibility` properties of the
/// children are ignored for selection (§5.7.3).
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
    // Manual inheritance only applies inside a `<use>` shadow tree; otherwise
    // Stylo already resolved inherited properties along the real DOM ancestry.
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
///
/// Looks up the referenced element by its `#id`, builds its render node, and
/// clones it as a child. The `<use>` element's `x`/`y` translate the
/// instantiated content; for a referenced `<symbol>` or nested `<svg>`, the
/// `<use>` element's `width`/`height` (and, for `<symbol>`, also `x`/`y`)
/// override the referenced element's viewport geometry (§5.6.2). A negative
/// `width` or `height` is an error and a value of zero disables rendering
/// (§5.6.3).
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
    // Instances rendered by this `<use>` are retargeted to it, so pointer
    // events inside the instance target the authored `<use>` element (not the
    // referenced element inside `<defs>`), matching browsers.
    let use_source = node.opaque().0;

    // Extract href reference.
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

    let Some(ref_id) = ref_id else { return (vec![], CrossRef::None) };
    if state.resolving.contains(&ref_id) {
        return (vec![], CrossRef::Complex);
    }

    // Parse `x`/`y`/`width`/`height` — percentages resolve against the current
    // viewport (`x`/`width` against width, `y`/`height` against height).
    let parse_coord = |attr: &str, reference: f32| -> Option<f32> {
        element
            .attribute_as_str(&ns!(), &LocalName::from(attr))
            .and_then(|v| parse_length_value(v, 16.0, reference))
    };
    let use_x = parse_coord("x", vw);
    let use_y = parse_coord("y", vh);
    let use_width = parse_coord("width", vw);
    let use_height = parse_coord("height", vh);

    // §5.6.3: a negative `width`/`height` on `<use>` is an error (render
    // nothing); a value of zero disables rendering of the instantiated content.
    if use_width.is_some_and(|w| w < 0.0) || use_height.is_some_and(|h| h < 0.0) {
        return (vec![], CrossRef::Complex);
    }
    if use_width.is_some_and(|w| w == 0.0) || use_height.is_some_and(|h| h == 0.0) {
        return (vec![], CrossRef::Complex);
    }

    // §5.6: bound `<use>` expansion. A deep acyclic chain — where each reference
    // is a distinct id, so the cycle guard above never trips — would otherwise
    // overflow the stack (README §9.2, issue #3).
    if state.use_depth >= MAX_USE_DEPTH {
        return (vec![], CrossRef::Complex);
    }
    state.use_depth += 1;

    state.resolving.insert(ref_id.clone());

    let offset = (use_x, use_y);

    // Build target and clone with optional translation.
    let target = builder.element_ids.get(&ref_id).copied();
    let target_element = target.as_ref().and_then(|n| n.as_element());

    // The referenced element's viewport attributes, used when the target is a
    // `<symbol>` or nested `<svg>` whose viewport geometry the `<use>` may
    // override (§5.6.2).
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

    // A `<use>` whose target is itself cross-reference-free can be cached: the
    // target's version + style fingerprint when the `<use>` needs rebuilding. A
    // target that is missing, fails to build, or contains its own cross-reference
    // leaves the `<use>` uncached (or, for a missing target, caches it as an
    // ordinary empty subtree).
    let cross_ref = match (&target, &target_build) {
        (None, _) => CrossRef::None,
        (Some(target_node), Some((_, CrossRef::None))) => {
            CrossRef::Simple(CrossRefFingerprint {
                version: target_node.inclusive_descendants_version(),
                style: builder.computed_style(*target_node),
            })
        },
        _ => CrossRef::Complex,
    };

    let result = target_build
        .map(|(target_node, _cross_ref)| {
            // Shadow content is always freshly built (never cached) because it
            // is produced with `inherited = Some(use_style)`, so the subtree is
            // still uniquely owned here.
            let target_node =
                Arc::try_unwrap(target_node).expect("`<use>` shadow content is uniquely owned");

            // Shared helper: apply `<use>` x/y offset as a translate transform.
            // `x` and `y` are independent and each default to 0 (§5.6), so a
            // `<use>` that specifies only one axis must still translate by the
            // given axis (the missing axis translates by 0).
            let apply_offset = |node: &mut SvgNode| {
                let dx = offset.0.unwrap_or(0.0);
                let dy = offset.1.unwrap_or(0.0);
                if dx != 0.0 || dy != 0.0 {
                    node.transforms.insert(0, TransformOp::Translate(dx, dy));
                }
            };

            let is_symbol = matches!(&target_node.tag, SvgTag::Container(Container::Symbol));
            let is_svg = matches!(&target_node.tag, SvgTag::Container(Container::Svg));

            // `<symbol>` is never rendered directly. When referenced by `<use>`
            // it establishes a viewport (like a nested `<svg>`) from its own
            // `viewBox` / `x` / `y` / `width` / `height`, with the `<use>`
            // element's attributes taking precedence (§5.5, §5.6.2).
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
                    retarget_shadow_sources_children(&mut wrapper.children, use_source);
                    return vec![Arc::new(wrapper)];
                }

                // No viewBox and no geometry — unwrap the children with the
                // x/y offset applied.
                let mut children = target_node.children;
                for child in &mut children {
                    if let Some(child) = Arc::get_mut(child) {
                        apply_offset(child);
                        retarget_shadow_sources(child, use_source);
                    }
                }
                return children;
            }

            let mut cloned = target_node;
            retarget_shadow_sources(&mut cloned, use_source);
            // §5.6.2: for a referenced nested `<svg>`, the `<use>` element's
            // `width`/`height` override the `<svg>` element's.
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

/// Retarget every node in a `<use>` shadow tree to the `<use>` element.
///
/// Pointer events inside a `<use>` instance target the `<use>` element itself
/// (the element the author wrote), not the referenced element inside `<defs>`.
/// Only uniquely-owned nodes are rewritten; shared definition nodes are left
/// untouched (their subtree is shared, so rewriting would mutate the original).
fn retarget_shadow_sources(node: &mut SvgNode, source: usize) {
    node.source_node = Some(source);
    retarget_shadow_sources_children(&mut node.children, source);
}

fn retarget_shadow_sources_children(children: &mut [Arc<SvgNode>], source: usize) {
    for child in children {
        if let Some(child) = Arc::get_mut(child) {
            retarget_shadow_sources(child, source);
        }
    }
}
