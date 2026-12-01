/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! SVG render tree traversal.
//!
//! Walks the [`SvgTree`] recursively, applying transforms, clip-paths,
//! masks, and filters at each node, then dispatching to shape/text/image
//! renderers that emit WebRender display list commands.

use std::rc::Rc;

use euclid::Transform2D;
use kurbo::BezPath;
use webrender_api::units::{LayoutPoint, LayoutRect, LayoutSize};
use webrender_api::{
    ClipChainId, DisplayListBuilder, MixBlendMode, PrimitiveFlags, PropertyBinding, RasterSpace,
    ReferenceFrameKind, SpatialId, StackingContextFlags, TransformStyle,
};

use crate::RasterSink;
use crate::model::document::*;
use crate::model::element::*;
use crate::model::style::paint_servers::PaintServer;
use crate::model::units::Opacity;
use crate::render::effects::clip::{MaskClip, build_mask_clips, resolve_node_clip_path};
use crate::render::effects::filter::{get_filter_ops, node_local_bounds, FilterOps};
use crate::render::effects::group::{rasterize_masked_group, rasterize_opacity_group};
use crate::render::effects::mask::{MaskRaster, rasterize_mask};
use crate::render::geometry::{ComplexClip, text_to_bez_path};
use crate::render::renderer::path::rasterize_bez;
use crate::render::renderer::{
    Render, RenderContext, clip_chain_option, color_interpolation_of_style,
    non_scaling_stroke_style, transform,
};

// ======================= Public Entry Point =======================

/// Render an entire SVG tree into a WebRender display list.
///
/// 1. Set up the SVG viewport clip (unless `overflow: visible`).
/// 2. Push a viewBox reference frame (if a viewBox is defined).
/// 3. Walk the tree starting from the root node.
pub fn render_svg_tree(
    tree: &SvgTree,
    svg_origin: &LayoutPoint,
    svg_size: LayoutSize,
    device_scale: f32,
    spatial_id: SpatialId,
    clip_chain_id: ClipChainId,
    sink: &RasterSink,
    wr: &mut DisplayListBuilder,
) {
    let svg_clip_chain =
        build_viewport_clip(tree, svg_origin, svg_size, spatial_id, clip_chain_id, wr);

    let (root_origin, root_spatial_id, pop_frame, viewbox) =
        push_viewbox_frame(tree, svg_origin, svg_size, spatial_id, wr);

    let viewbox_scale = viewbox.as_ref().map(|v| (v.sx, v.sy)).unwrap_or((1.0, 1.0));
    // Fold the root viewBox translation into the raster offset up front. The
    // scale is applied during rasterization (via `viewbox_scale`), and the
    // document-space `svg_origin` is added back when the rasters are finalized
    // below. Keeping the full translation in `raster_offset` also lets the
    // traversal detect a non-identity viewBox (to rasterize native shapes).
    let root_raster_offset = viewbox
        .as_ref()
        .map(|v| LayoutPoint::new(v.ox - v.min_x * v.sx, v.oy - v.min_y * v.sy))
        .unwrap_or(LayoutPoint::zero());
    // The root viewport clips its content to `svg_size` (unless overflow is
    // visible). Native primitives are clipped by `svg_clip_chain` at composite
    // time, but CPU-rasterized shapes are sized from their own bounding box —
    // they need the same rect as `clip_rect` so off-screen geometry (huge
    // coordinates / stroke widths) can't size an enormous pixmap.
    let root_clip = if tree.viewport.overflow_visible {
        None
    } else {
        Some(LayoutRect::from_origin_and_size(LayoutPoint::zero(), svg_size))
    };
    let defs = tree.defs();
    render_node(
        &tree.root,
        &root_origin,
        root_spatial_id,
        svg_clip_chain,
        wr,
        (1.0, 1.0),
        1.0,
        viewbox_scale,
        device_scale,
        root_raster_offset,
        root_clip,
        Transform2D::<f32, (), ()>::identity(),
        sink,
        None,
        &[],
        defs,
    );

    if pop_frame {
        wr.pop_reference_frame();
    }
}

/// The resolved viewBox → viewport transform.
struct ViewboxTransform {
    sx: f32,
    sy: f32,
    ox: f32,
    oy: f32,
    min_x: f32,
    min_y: f32,
}

// ======================= Viewport Setup =======================

/// Build a clip chain that confines rendering to the SVG viewport bounds.
/// Skipped when the SVG element has `overflow: visible`.
fn build_viewport_clip(
    tree: &SvgTree,
    svg_origin: &LayoutPoint,
    svg_size: LayoutSize,
    spatial_id: SpatialId,
    clip_chain_id: ClipChainId,
    wr: &mut DisplayListBuilder,
) -> ClipChainId {
    if tree.viewport.overflow_visible {
        return clip_chain_id;
    }
    let svg_bounds = LayoutRect::from_origin_and_size(*svg_origin, svg_size);
    let svg_clip_id = wr.define_clip_rect(spatial_id, svg_bounds);
    wr.define_clip_chain(clip_chain_option(clip_chain_id), [svg_clip_id])
}

/// Push a reference frame that implements the viewBox → viewport transform.
/// Returns `(new_origin, new_spatial_id, should_pop, viewbox_transform)`.
fn push_viewbox_frame(
    tree: &SvgTree,
    svg_origin: &LayoutPoint,
    svg_size: LayoutSize,
    spatial_id: SpatialId,
    wr: &mut DisplayListBuilder,
) -> (LayoutPoint, SpatialId, bool, Option<ViewboxTransform>) {
    let Some(ref vb) = tree.viewport.view_box else {
        return (*svg_origin, spatial_id, false, None);
    };
    let (sx, sy, ox, oy) = compute_viewbox_transform(
        vb.width.get(),
        vb.height.get(),
        svg_size.width,
        svg_size.height,
        tree.viewport.aspect_ratio.as_ref(),
    );
    let t1 = Transform2D::<f32, (), ()>::translation(-vb.min_x.get(), -vb.min_y.get());
    let s = Transform2D::<f32, (), ()>::scale(sx, sy);
    let t2 = Transform2D::<f32, (), ()>::translation(ox, oy);
    let combined = t1.then(&s).then(&t2);
    let lt = transform::to_layout_transform(&combined);
    let fid = wr.push_reference_frame(
        *svg_origin,
        spatial_id,
        TransformStyle::Flat,
        PropertyBinding::Value(lt),
        ReferenceFrameKind::Transform {
            is_2d_scale_translation: false,
            should_snap: false,
            paired_with_perspective: false,
        },
    );
    (
        LayoutPoint::new(0.0, 0.0),
        fid,
        true,
        Some(ViewboxTransform {
            sx,
            sy,
            ox,
            oy,
            min_x: vb.min_x.get(),
            min_y: vb.min_y.get(),
        }),
    )
}

// ======================= Bundled Parameter Structs =======================

/// Bundled effect parameters — reduces argument count for `emit_shape`.
struct EffectParams<'a> {
    mask: &'a Option<ResolvedMask>,
    complex_clips: &'a [ComplexClip],
    filter_ops: &'a Option<FilterOps>,
}

/// A resolved mask: either a CPU-rasterized luminance/alpha pixmap (real mask
/// semantics — see [`crate::render::effects::mask`]) or a set of geometric clips (the
/// legacy approximation, kept for `objectBoundingBox` masks and non-rasterizable
/// content such as text-only masks).
#[derive(Clone)]
enum ResolvedMask {
    Raster(Rc<MaskRaster>),
    Clips(Vec<MaskClip>),
    /// The mask reference resolves but has no renderable content: an empty mask
    /// is all-transparent, so the masked element is hidden entirely.
    Empty,
}

// ======================= Tree Traversal =======================

/// Render a single node and recurse into its children.
///
/// For each node:
/// 1. Skip if `display: none`.
/// 2. Apply SVG transforms (translate, scale, rotate, …).
/// 3. Resolve and apply clip-path, mask, and filter effects.
/// 4. Render the shape/text/image.
/// 5. Recurse into children with the updated clip chain.
fn render_node(
    node: &SvgNode,
    svg_origin: &LayoutPoint,
    spatial_id: SpatialId,
    clip_chain_id: ClipChainId,
    wr: &mut DisplayListBuilder,
    parent_scale: (f32, f32),
    group_opacity: f32,
    viewbox_scale: (f32, f32),
    device_scale: f32,
    mut raster_offset: LayoutPoint,
    mut clip_rect: Option<LayoutRect>,
    mut node_xform: Transform2D<f32, (), ()>,
    sink: &RasterSink,
    inherited_mask: Option<ResolvedMask>,
    inherited_complex_clips: &[ComplexClip],
    defs: Defs<'_>,
) {
    if !node.style.is_displayed() {
        return;
    }

    // Step 1 — Apply transforms.
    let (mut cur_origin, mut cur_spatial_id, mut pushed_count, accumulated_scale) =
        apply_node_transforms(node, svg_origin, spatial_id, parent_scale, wr);

    // Fold the node's own transform into the raster-space affine so the
    // CPU-rasterized path can apply it (it bypasses the reference frame).
    // `a.then(b) == b * a`, so compose as `node_xform * node_matrix`.
    node_xform = transform::compute_transform_matrix(&node.transforms).then(&node_xform);

    // Step 2 — Establish a nested viewport for nested `<svg>` elements. When a
    // viewBox is present, push the viewBox → viewport reference frame (native
    // shapes) and fold its translation into `raster_offset` (CPU-rasterized
    // shapes, which bypass reference frames).
    let mut cur_clip_chain = clip_chain_id;
    let mut cur_viewbox_scale = viewbox_scale;
    if let Some(vp) = &node.viewport {
        let vp_origin = LayoutPoint::new(cur_origin.x + vp.x.get(), cur_origin.y + vp.y.get());

        // Sub-viewport clip: a nested `<svg>` clips its content to its own
        // viewport (unless `overflow: visible`). It is enforced two ways so
        // both rendering paths respect it:
        //  - `clip_rect` (raster space) crops the CPU-rasterized pixmap;
        //  - a WebRender clip chain (parent spatial node) clips the native
        //    primitives to the same viewport rect.
        if !vp.viewport.overflow_visible {
            let clip_origin = LayoutPoint::new(
                raster_offset.x + cur_viewbox_scale.0 * vp.x.get(),
                raster_offset.y + cur_viewbox_scale.1 * vp.y.get(),
            );
            let clip_size = LayoutSize::new(
                cur_viewbox_scale.0 * vp.viewport.width.get(),
                cur_viewbox_scale.1 * vp.viewport.height.get(),
            );
            let sub_clip = LayoutRect::from_origin_and_size(clip_origin, clip_size);
            clip_rect = match clip_rect {
                Some(existing) => Some(existing.intersection(&sub_clip).unwrap_or_else(|| {
                    // Non-overlapping viewports: clip everything (zero-size).
                    LayoutRect::from_origin_and_size(existing.min, LayoutSize::new(0.0, 0.0))
                })),
                None => Some(sub_clip),
            };

            // Native clip chain: confine rendering to the viewport rect in the
            // parent spatial node (before the viewBox reference frame is pushed
            // below), mirroring how the root viewport clip is built.
            let vp_bounds = LayoutRect::from_origin_and_size(
                vp_origin,
                LayoutSize::new(vp.viewport.width.get(), vp.viewport.height.get()),
            );
            let vp_clip_id = wr.define_clip_rect(cur_spatial_id, vp_bounds);
            cur_clip_chain = wr.define_clip_chain(clip_chain_option(cur_clip_chain), [vp_clip_id]);
        }

        // Resolve the viewBox → viewport mapping, or the identity when the
        // nested `<svg>` has no `viewBox`. Either way the nested viewport's
        // `x`/`y` must translate its content into the parent coordinate system.
        let (sx, sy, ox, oy, min_x, min_y) = match vp.viewport.view_box.as_ref() {
            Some(vb) => {
                let (sx, sy, ox, oy) = compute_viewbox_transform(
                    vb.width.get(),
                    vb.height.get(),
                    vp.viewport.width.get(),
                    vp.viewport.height.get(),
                    vp.viewport.aspect_ratio.as_ref(),
                );
                (sx, sy, ox, oy, vb.min_x.get(), vb.min_y.get())
            },
            None => (1.0, 1.0, 0.0, 0.0, 0.0, 0.0),
        };

        // Translation that maps nested user space → parent space:
        //   p -> scale(p - min) + offset, then + (x, y)
        //   = scale*p + (x + offset - scale*min)
        let tx = vp.x.get() + ox - min_x * sx;
        let ty = vp.y.get() + oy - min_y * sy;
        raster_offset = LayoutPoint::new(
            raster_offset.x + cur_viewbox_scale.0 * tx,
            raster_offset.y + cur_viewbox_scale.1 * ty,
        );

        let t1 = Transform2D::<f32, (), ()>::translation(-min_x, -min_y);
        let s = Transform2D::<f32, (), ()>::scale(sx, sy);
        let t2 = Transform2D::<f32, (), ()>::translation(ox, oy);
        let combined = t1.then(&s).then(&t2);
        let lt = transform::to_layout_transform(&combined);
        cur_spatial_id = wr.push_reference_frame(
            vp_origin,
            cur_spatial_id,
            TransformStyle::Flat,
            PropertyBinding::Value(lt),
            ReferenceFrameKind::Transform {
                is_2d_scale_translation: false,
                should_snap: false,
                paired_with_perspective: false,
            },
        );
        cur_origin = LayoutPoint::new(0.0, 0.0);
        pushed_count += 1;
        cur_viewbox_scale = (cur_viewbox_scale.0 * sx, cur_viewbox_scale.1 * sy);
    }

    // Step 3 — Resolve effects (clip-path, mask, filter).
    let ResolvedEffects {
        clip_chain,
        mask,
        complex_clips: own_complex_clips,
        filter_ops,
    } = resolve_node_effects(
        node,
        &cur_origin,
        cur_spatial_id,
        cur_clip_chain,
        wr,
        node_xform,
        raster_offset,
        cur_viewbox_scale,
        device_scale,
        inherited_mask.as_ref(),
        defs,
    );

    // Combine ancestor clip-path geometry (from enclosing groups) with this
    // node's own. Native shapes get the equivalent through the accumulated
    // `clip_chain`; `complex_clips` is the vello-raster fallback for shapes
    // that bypass the native clip chain (paths/polygons/polylines), so it must
    // be threaded to every descendant.
    let mut complex_clips = inherited_complex_clips.to_vec();
    complex_clips.extend(own_complex_clips);

    // Group opacity accumulates multiplicatively down the tree: each element's
    // own `opacity` composes with every ancestor group's. When a container can
    // be flattened, its subtree is composited offscreen and the container's own
    // opacity is applied to the finished composite once (a group compositing
    // operation — see `rasterize_opacity_group`); only the leftover accumulated
    // ancestor opacity is threaded down to the leaves. Leaves that can't be
    // grouped (or whose group isn't flat) bake the combined value into their
    // paint alpha (vello rasters carry it into their pixels). This avoids a
    // stacking-context opacity filter, which cannot reach CPU-rasterized
    // images (they are pushed with the outer SVG spatial id).
    let effective_opacity = group_opacity * node.style.opacity.get();

    // Step 4 — Render the element.
    //
    // A container that owns a raster mask is composited as a group: its subtree
    // is rendered into one offscreen pixmap and masked once, so overlapping
    // children are not double-masked (masking each leaf independently and then
    // source-over compositing them lets the background bleed through). This only
    // applies when the subtree is flat (no nested viewports/effects; child
    // transforms are composed per-leaf), the group itself has no filter or
    // clip-path, and every leaf paint is solid/gradient — otherwise we fall back
    // to the per-leaf masking path.
    //
    // The same offscreen compositing handles a container's own `opacity`:
    // children composite among themselves at full strength, then the finished
    // group is faded once. Folding the group opacity into each leaf's paint
    // instead lets overlapping children over-composite (a 50%-opaque group with
    // two overlapping opaque children shows a darker overlap than one uniform
    // 50% fade). Containers that own a mask keep the masked-group path below.
    let group_composited = match &mask {
        Some(ResolvedMask::Raster(raster))
            if matches!(node.tag, SvgTag::Container(_))
                && node.style.mask.is_some()
                && filter_ops.is_none()
                && complex_clips.is_empty() =>
        {
            rasterize_masked_group(
                node,
                raster.as_ref(),
                &raster_offset,
                node_xform,
                cur_viewbox_scale,
                device_scale,
                effective_opacity,
                clip_rect,
                defs,
                wr,
                sink,
            )
        },
        None
            if matches!(node.tag, SvgTag::Container(Container::Group | Container::Use))
                && node.style.opacity.get() < 1.0
                && node.style.clip_path.is_none()
                && node.style.basic_shape_clip.is_none()
                && filter_ops.is_none()
                && complex_clips.is_empty() =>
        {
            rasterize_opacity_group(
                node,
                group_opacity,
                node.style.opacity.get(),
                &raster_offset,
                node_xform,
                cur_viewbox_scale,
                device_scale,
                clip_rect,
                defs,
                wr,
                sink,
            )
        },
        _ => false,
    };

    if !group_composited {
        let shape_params = EffectParams {
            mask: &mask,
            complex_clips: &complex_clips,
            filter_ops: &filter_ops,
        };
        emit_element(
            node,
            &cur_origin,
            cur_spatial_id,
            clip_chain,
            accumulated_scale,
            effective_opacity,
            wr,
            &shape_params,
            cur_viewbox_scale,
            device_scale,
            raster_offset,
            clip_rect,
            node_xform,
            sink,
            defs,
        );

        // Step 5 — Recurse into children. A container's filter applies to the
        // whole rendered subtree, so wrap the recursion in a filter stacking
        // context (shapes and leaves push their own filter around `emit_element`
        // above).
        let container_filter_pushed = if matches!(node.tag, SvgTag::Container(_)) {
            push_filter_context(&filter_ops, cur_spatial_id, clip_chain, wr)
        } else {
            false
        };

        recurse_children(
            node,
            &cur_origin,
            cur_spatial_id,
            clip_chain,
            accumulated_scale,
            effective_opacity,
            wr,
            cur_viewbox_scale,
            device_scale,
            raster_offset,
            clip_rect,
            node_xform,
            sink,
            mask,
            &complex_clips,
            defs,
        );

        if container_filter_pushed {
            wr.pop_stacking_context();
        }
    }

    // Step 6 — Pop transform reference frames.
    for _ in 0..pushed_count {
        wr.pop_reference_frame();
    }
}

/// The resolved effects for a node — clip chain, mask, filter ops.
struct ResolvedEffects {
    clip_chain: ClipChainId,
    mask: Option<ResolvedMask>,
    complex_clips: Vec<ComplexClip>,
    filter_ops: Option<FilterOps>,
}

/// Resolve clip-path, mask, and filter effects for a node.
#[allow(clippy::too_many_arguments)]
fn resolve_node_effects(
    node: &SvgNode,
    cur_origin: &LayoutPoint,
    cur_spatial_id: SpatialId,
    parent_clip_chain: ClipChainId,
    wr: &mut DisplayListBuilder,
    node_xform: Transform2D<f32, (), ()>,
    raster_offset: LayoutPoint,
    viewbox_scale: (f32, f32),
    device_scale: f32,
    inherited_mask: Option<&ResolvedMask>,
    defs: Defs<'_>,
) -> ResolvedEffects {
    let (node_clip_chain, complex_clips) =
        resolve_node_clip_path(node, cur_origin, cur_spatial_id, parent_clip_chain, wr, defs);
    let mask = resolve_node_mask(
        node,
        cur_origin,
        cur_spatial_id,
        node_clip_chain,
        wr,
        node_xform,
        raster_offset,
        viewbox_scale,
        device_scale,
        inherited_mask,
        defs,
    );
    let filter_ops = get_filter_ops(node, *cur_origin, defs);

    ResolvedEffects {
        clip_chain: if node_clip_chain != parent_clip_chain {
            node_clip_chain
        } else {
            parent_clip_chain
        },
        mask,
        complex_clips,
        filter_ops,
    }
}

/// Resolve a node's `mask` reference into a [`ResolvedMask`].
///
/// `maskContentUnits="userSpaceOnUse"` masks are CPU-rasterized into a
/// luminance/alpha pixmap (real mask semantics). `objectBoundingBox` masks and
/// content that can't be rasterized (e.g. text-only masks) keep the legacy
/// geometric-clip approximation. A node with no mask of its own inherits the
/// enclosing group's mask.
#[allow(clippy::too_many_arguments)]
fn resolve_node_mask(
    node: &SvgNode,
    cur_origin: &LayoutPoint,
    cur_spatial_id: SpatialId,
    parent_clip_chain: ClipChainId,
    wr: &mut DisplayListBuilder,
    node_xform: Transform2D<f32, (), ()>,
    raster_offset: LayoutPoint,
    viewbox_scale: (f32, f32),
    device_scale: f32,
    inherited_mask: Option<&ResolvedMask>,
    defs: Defs<'_>,
) -> Option<ResolvedMask> {
    let Some(mask_def) = node
        .style
        .mask
        .as_ref()
        .and_then(|m| m.resolve(&defs.masks))
    else {
        return inherited_mask.cloned();
    };

    // Real luminance/alpha masking works for both unit systems: the masked
    // element's bounding box is resolved once and passed to the rasterizer so
    // `objectBoundingBox` content is scaled correctly.
    let element_bbox = node_local_bounds(node);
    if let Some(raster) = rasterize_mask(
        mask_def,
        &raster_offset,
        node_xform,
        viewbox_scale,
        device_scale,
        element_bbox,
        defs,
    ) {
        return Some(ResolvedMask::Raster(Rc::new(raster)));
    }

    // Fall back to geometric clips only for non-rasterizable mask content (e.g.
    // a text-only mask, which has no shape leaves to rasterize).
    if let Some(clips) =
        build_mask_clips(node, cur_origin, cur_spatial_id, parent_clip_chain, wr, defs)
    {
        return Some(ResolvedMask::Clips(clips));
    }

    // The mask reference resolves but has no content: an empty mask is
    // all-transparent, so the element is hidden entirely (matching Chrome).
    Some(ResolvedMask::Empty)
}

// ======================= Transforms =======================

/// Apply all [`TransformOp`]s on a node, pushing WebRender reference frames.
///
/// Returns the new origin, spatial ID, number of pushed frames (for later popping),
/// and the accumulated scale (for `vector-effect: non-scaling-stroke`).
fn apply_node_transforms(
    node: &SvgNode,
    svg_origin: &LayoutPoint,
    spatial_id: SpatialId,
    parent_scale: (f32, f32),
    wr: &mut DisplayListBuilder,
) -> (LayoutPoint, SpatialId, u32, (f32, f32)) {
    let mut cur_spatial_id = spatial_id;
    let mut cur_origin = *svg_origin;
    let mut pushed_count: u32 = 0;
    let node_scale = transform::compute_transform_scale(&node.transforms);
    let accumulated_scale = (parent_scale.0 * node_scale.0, parent_scale.1 * node_scale.1);
    for op in &node.transforms {
        let result = transform::apply_transform_op(op, cur_origin, cur_spatial_id, wr);
        cur_origin = result.child_origin;
        cur_spatial_id = result.child_spatial_id;
        if result.pushed_frame {
            pushed_count += 1;
        }
    }
    (cur_origin, cur_spatial_id, pushed_count, accumulated_scale)
}

// ======================= Shape Rendering =======================

/// Dispatch rendering to the correct path based on the node's [`SvgTag`].
fn emit_element(
    node: &SvgNode,
    cur_origin: &LayoutPoint,
    cur_spatial_id: SpatialId,
    node_clip_chain: ClipChainId,
    accumulated_scale: (f32, f32),
    opacity: f32,
    wr: &mut DisplayListBuilder,
    params: &EffectParams,
    viewbox_scale: (f32, f32),
    device_scale: f32,
    raster_offset: LayoutPoint,
    clip_rect: Option<LayoutRect>,
    node_xform: Transform2D<f32, (), ()>,
    sink: &RasterSink,
    defs: Defs<'_>,
) {
    // An empty mask hides the element entirely (a mask with no content is
    // all-transparent), so draw nothing — matching Chrome.
    if matches!(params.mask, Some(ResolvedMask::Empty)) {
        return;
    }

    match &node.tag {
        SvgTag::Shape(shape) => emit_shape(
            shape,
            node.style.clone(),
            cur_origin,
            cur_spatial_id,
            node_clip_chain,
            accumulated_scale,
            opacity,
            wr,
            params,
            viewbox_scale,
            device_scale,
            raster_offset,
            clip_rect,
            node_xform,
            sink,
            defs,
        ),
        SvgTag::Text(text) => emit_leaf(
            text,
            node,
            cur_origin,
            cur_spatial_id,
            node_clip_chain,
            opacity,
            wr,
            params,
            viewbox_scale,
            device_scale,
            raster_offset,
            clip_rect,
            node_xform,
            sink,
            defs,
        ),
        SvgTag::Image(img) => emit_leaf(
            img,
            node,
            cur_origin,
            cur_spatial_id,
            node_clip_chain,
            opacity,
            wr,
            params,
            viewbox_scale,
            device_scale,
            raster_offset,
            clip_rect,
            node_xform,
            sink,
            defs,
        ),
        SvgTag::Container(_) => {},
    }
}

/// Render a geometric shape with full clip-path, mask, and filter support.
fn emit_shape(
    shape: &crate::model::element::shape::Shape,
    mut style: crate::model::style::NodeStyle,
    cur_origin: &LayoutPoint,
    cur_spatial_id: SpatialId,
    node_clip_chain: ClipChainId,
    accumulated_scale: (f32, f32),
    opacity: f32,
    wr: &mut DisplayListBuilder,
    params: &EffectParams,
    viewbox_scale: (f32, f32),
    device_scale: f32,
    raster_offset: LayoutPoint,
    clip_rect: Option<LayoutRect>,
    node_xform: Transform2D<f32, (), ()>,
    sink: &RasterSink,
    defs: Defs<'_>,
) {
    if !style.is_visible() {
        return;
    }

    // Fold the accumulated group opacity (this node's own `opacity` × all
    // ancestor groups) into the style, so every downstream paint — native
    // primitives, gradient stops, and vello rasters alike — bakes it in.
    style.opacity = Opacity::new(opacity);

    let pushed_filter = push_filter_context(params.filter_ops, cur_spatial_id, node_clip_chain, wr);

    // Factor the repeated `draw_shape` call into a closure so the mask fan-out
    // only varies the clip chain, complex clips, and alpha mask. The closure is
    // scoped so it releases its mutable borrow of `wr` before the filter context
    // is popped below.
    {
        let mut draw = |clip_chain: ClipChainId,
                        complex_clips: &[ComplexClip],
                        alpha_mask: Option<&MaskRaster>| {
            draw_shape(
                shape,
                &style,
                cur_origin,
                cur_spatial_id,
                clip_chain,
                accumulated_scale,
                complex_clips,
                wr,
                viewbox_scale,
                device_scale,
                raster_offset,
                clip_rect,
                node_xform,
                sink,
                alpha_mask,
                defs,
            );
        };

        match &params.mask {
            Some(ResolvedMask::Raster(raster)) => {
                // Real luminance/alpha mask: force CPU rasterization and multiply
                // the content's alpha by the mask value.
                draw(node_clip_chain, params.complex_clips, Some(raster.as_ref()));
            },
            Some(ResolvedMask::Clips(clips)) => {
                for mask_clip in clips {
                    // Each mask pass inherits the node's clip-path geometry plus
                    // the mask shape's own complex clip (if any).
                    let mut combined = params.complex_clips.to_vec();
                    if let Some(c) = &mask_clip.complex {
                        combined.push(c.clone());
                    }
                    draw(mask_clip.chain, &combined, None);
                }
            },
            Some(ResolvedMask::Empty) => {},
            None => {
                draw(node_clip_chain, params.complex_clips, None);
            },
        }
    }

    if pushed_filter {
        wr.pop_stacking_context();
    }
}

/// Emit a single render call for the shape (or one of its mask-clipped copies).
#[allow(clippy::too_many_arguments)]
fn draw_shape(
    shape: &crate::model::element::shape::Shape,
    style: &crate::model::style::NodeStyle,
    svg_origin: &LayoutPoint,
    spatial_id: SpatialId,
    clip_chain_id: ClipChainId,
    accumulated_scale: (f32, f32),
    complex_clips: &[ComplexClip],
    wr: &mut DisplayListBuilder,
    viewbox_scale: (f32, f32),
    device_scale: f32,
    raster_offset: LayoutPoint,
    clip_rect: Option<LayoutRect>,
    node_xform: Transform2D<f32, (), ()>,
    sink: &RasterSink,
    alpha_mask: Option<&MaskRaster>,
    defs: Defs<'_>,
) {
    // Shapes render through one of two paths: a native path that pushes
    // WebRender primitives inline (`push_rect`, `push_border`, `push_gradient`),
    // and a vello_cpu raster path for the cases WebRender can't express
    // (arbitrary paths/polygons/polylines, dashed rect borders, unsupported
    // gradients). Native items are emitted in document order, so mixing them
    // with the inline rasters preserves paint order.
    let has_paint = style.fill.is_some() || style.stroke.is_some();
    // Pattern fills/strokes can't be rasterized by vello_cpu (it only handles
    // solid colors and gradients), so route them through the native renderer,
    // which tiles the pattern via `fill_rect_with_pattern`.
    let has_pattern = style_has_pattern(style, defs);
    // A raster mask must be multiplied into the content's alpha at raster time,
    // so it forces the vello path (WebRender can't express it as a clip). A
    // non-native clip (polygon/path, whose only native form is a bounding-rect
    // approximation) also forces rasterization so vello can apply the exact
    // clip. Native-expressible clips (circle/rect/rounded-rect) do NOT force
    // rasterization: native shapes keep using their exact clip chain, and only
    // rasterized shapes apply the matching `ComplexClip`.
    let force_raster = alpha_mask.is_some() || complex_clips.iter().any(|clip| !clip.native);

    // Convert the shape to a bez path once and reuse it between the raster pass
    // and marker placement (both would otherwise re-derive it from `Shape`).
    // Only the vello raster path computes it eagerly; marker placement falls
    // back to `shape_vertices`'s own conversion when rasterization was handled
    // natively, so native shapes never pay for the conversion.
    let mut bez: Option<BezPath> = None;

    if has_paint && !has_pattern {
        // Rect/circle/ellipse whose fill and stroke are both native-eligible
        // gradients render natively via `emit_native_gradients`. Solid-painted
        // basic shapes (rect/circle/ellipse/line) also render natively. Only
        // the remainder — paths, polygons, polylines, dashed rect borders, and
        // gradients the native renderer can't express — is rasterized by vello.
        //
        // Non-native (polygon/path) clips already forced rasterization above, so
        // reaching the native path means every present clip is native-expressible
        // and already reflected in `clip_chain_id`; rasterized shapes still carry
        // the matching `ComplexClip` for vello, while native shapes use the chain.
        let mut handled = false;
        if !force_raster {
            handled = emit_native_gradients(
                shape,
                style,
                svg_origin,
                spatial_id,
                clip_chain_id,
                accumulated_scale,
                wr,
                sink,
                defs,
            );
            if !handled && is_native_solid_shape(shape, style, defs) {
                // Solid paint on the four basic shapes renders as native WebRender
                // primitives in paint order (rect/circle/ellipse → `push_rect` /
                // `push_border`; line → `stroke_line_segment`), so they stay
                // correctly ordered against surrounding rasters and native items.
                let mut ctx = RenderContext::new(
                    style,
                    *svg_origin,
                    spatial_id,
                    clip_chain_id,
                    &mut *wr,
                    accumulated_scale,
                    viewbox_scale,
                    device_scale,
                    raster_offset,
                    sink,
                    defs,
                );
                shape.render(&mut ctx);
                handled = true;
            }
        }
        if !handled {
            bez = shape.to_bez_path();
            if let Some(bez) = bez.as_ref() {
                // The node transform (translate/scale/rotate/…) is applied to the
                // path inside `rasterize_bez`; `raster_offset` carries only the
                // viewBox translation, and the document-space origin is added back
                // when the rasters are finalized in `render_svg_tree`.
                let raster_origin = raster_offset;
                rasterize_bez(
                    bez,
                    style.fill.as_ref(),
                    style.stroke.as_ref(),
                    style.opacity.get(),
                    &raster_origin,
                    viewbox_scale,
                    device_scale,
                    node_xform,
                    non_scaling_stroke_style(style),
                    clip_rect,
                    complex_clips,
                    wr,
                    sink,
                    alpha_mask,
                    shape.path_length(),
                    defs,
                    color_interpolation_of_style(style),
                    false,
                );
            }
        }
    }

    // Markers are drawn on top of the shape (paint-order default: fill → stroke
    // → markers).
    emit_markers(
        shape,
        bez.as_ref(),
        style,
        node_xform,
        viewbox_scale,
        device_scale,
        raster_offset,
        clip_rect,
        wr,
        sink,
        defs,
    );

    if !has_paint || has_pattern {
        // Native path — used for pattern paint servers (which vello_cpu can't
        // rasterize) and as a no-op fallback for shapes with neither paint nor
        // a bez path.
        let mut ctx = RenderContext::new(
            style,
            *svg_origin,
            spatial_id,
            clip_chain_id,
            &mut *wr,
            accumulated_scale,
            viewbox_scale,
            device_scale,
            raster_offset,
            sink,
            defs,
        );
        shape.render(&mut ctx);
    }
}

/// For rect/circle/ellipse shapes whose fill and stroke are both native-eligible
/// gradients, render them inline via the native shape renderer (which pushes
/// `create_gradient` + `push_gradient` immediately, in paint order). Returns
/// `true` when the shape was fully handled natively; `false` means the caller
/// should fall back to vello rasterization.
#[allow(clippy::too_many_arguments)]
fn emit_native_gradients(
    shape: &crate::model::element::shape::Shape,
    style: &crate::model::style::NodeStyle,
    svg_origin: &LayoutPoint,
    spatial_id: SpatialId,
    clip_chain_id: ClipChainId,
    accumulated_scale: (f32, f32),
    wr: &mut DisplayListBuilder,
    sink: &RasterSink,
    defs: Defs<'_>,
) -> bool {
    use crate::model::style::paint_servers::PaintServer;

    // Only bounded shapes (rect/circle/ellipse) can be clipped natively.
    let Some(rect) = shape.to_rect() else {
        return false;
    };
    let Some((bounds, _)) =
        crate::render::renderer::rect::rect_bounds_and_radii(&rect, *svg_origin)
    else {
        return false;
    };

    let mut ctx = RenderContext::new(
        style,
        *svg_origin,
        spatial_id,
        clip_chain_id,
        &mut *wr,
        accumulated_scale,
        (1.0, 1.0),
        1.0,
        LayoutPoint::zero(),
        sink,
        defs,
    );

    // Every present paint must be a native-eligible gradient. A solid color or a
    // dashed stroke forces a vello fallback so paint order and dash handling
    // stay correct (only fully-native shapes are safe to defer).
    let mut any_gradient = false;

    if let Some(fill) = &style.fill {
        let paint = fill
            .paint_server
            .as_ref()
            .and_then(|p| defs.resolve_paint_server(p));
        match &paint {
            Some(PaintServer::Gradient(def)) => {
                if crate::render::renderer::gradient::resolve_gradient(
                    def.as_ref(),
                    bounds,
                    &ctx,
                    fill.opacity.get() * style.opacity.get(),
                )
                .is_none()
                {
                    return false;
                }
                any_gradient = true;
            },
            _ => return false,
        }
    }

    if let Some(stroke) = &style.stroke {
        // Native gradient strokes can't express dash arrays.
        if stroke.dash_array.as_ref().is_some_and(|d| !d.is_empty()) {
            return false;
        }
        let paint = stroke
            .paint_server
            .as_ref()
            .and_then(|p| defs.resolve_paint_server(p));
        match &paint {
            Some(PaintServer::Gradient(def)) => {
                if crate::render::renderer::gradient::resolve_gradient(
                    def.as_ref(),
                    bounds,
                    &ctx,
                    stroke.opacity.get() * style.opacity.get(),
                )
                .is_none()
                {
                    return false;
                }
                any_gradient = true;
            },
            _ => return false,
        }
    }

    if !any_gradient {
        return false;
    }

    // Render natively; each gradient fill/stroke is pushed inline (in paint
    // order), so this shape keeps its position relative to surrounding items.
    shape.render(&mut ctx);
    true
}

/// Whether the style uses a `<pattern>` paint server for its fill or stroke.
fn style_has_pattern(style: &crate::model::style::NodeStyle, defs: Defs<'_>) -> bool {
    use crate::model::style::paint_servers::PaintServer;
    let fill_pattern = style
        .fill
        .as_ref()
        .and_then(|f| f.paint_server.as_ref())
        .and_then(|p| defs.resolve_paint_server(p))
        .is_some_and(|p| matches!(p, PaintServer::Pattern(_)));
    let stroke_pattern = style
        .stroke
        .as_ref()
        .and_then(|s| s.paint_server.as_ref())
        .and_then(|p| defs.resolve_paint_server(p))
        .is_some_and(|p| matches!(p, PaintServer::Pattern(_)));
    fill_pattern || stroke_pattern
}

/// Whether the shape's paint (fill and stroke) is fully solid and the shape is
/// one of the four "basic" shapes the native renderer can express directly:
/// rect/circle/ellipse via `push_rect`/`push_border`, and line via
/// `stroke_line_segment`. A dashed stroke on rect/circle/ellipse stays on vello
/// (the native border can't emit dashes), but line strokes handle dashes
/// natively.
fn is_native_solid_shape(
    shape: &crate::model::element::shape::Shape,
    style: &crate::model::style::NodeStyle,
    defs: Defs<'_>,
) -> bool {
    use crate::model::element::shape::Shape;
    use crate::model::style::paint_servers::PaintServer;

    let fill_is_solid = style.fill.as_ref().map_or(true, |f| {
        let paint = f
            .paint_server
            .as_ref()
            .and_then(|p| defs.resolve_paint_server(p));
        matches!(paint, None | Some(PaintServer::Solid(_)))
    });
    let stroke_is_solid = style.stroke.as_ref().map_or(true, |s| {
        let paint = s
            .paint_server
            .as_ref()
            .and_then(|p| defs.resolve_paint_server(p));
        matches!(paint, None | Some(PaintServer::Solid(_)))
    });
    if !fill_is_solid || !stroke_is_solid {
        return false;
    }

    let has_dash = style
        .stroke
        .as_ref()
        .and_then(|s| s.dash_array.as_ref())
        .is_some_and(|d| !d.is_empty());

    match shape {
        Shape::Line(_) => true,
        Shape::Rect(rect) => {
            if has_dash {
                return false;
            }
            // WebRender's native border renderer snaps a rect's edges and
            // border widths to whole device pixels. A centred stroke only lands
            // on the pixel grid when the rect edges and half the stroke width
            // are integers; otherwise Chrome antialiases the sub-pixel edges
            // while Servo would render them crisp and shifted. Route those
            // rects through the antialiased vello raster path instead.
            if let Some(stroke) = &style.stroke {
                let on_grid = |v: f32| (v - v.round()).abs() < 1e-4;
                let half_width = stroke.width.get() / 2.0;
                if !on_grid(half_width) ||
                    !on_grid(rect.x.get()) ||
                    !on_grid(rect.y.get()) ||
                    !on_grid(rect.x.get() + rect.width.get()) ||
                    !on_grid(rect.y.get() + rect.height.get())
                {
                    return false;
                }
            }
            true
        },
        Shape::Circle(_) | Shape::Ellipse(_) => !has_dash,
        _ => false,
    }
}

// ======================= Marker Rendering =======================

/// Compute the vertices of a marker-bearing shape (`line`/`polyline`/`polygon`/
/// `path`), in the shape's local coordinate space. Returns `None` for shapes
/// that don't carry markers (rect/circle/ellipse).
fn shape_vertices(
    shape: &crate::model::element::shape::Shape,
    bez: Option<&BezPath>,
) -> Option<Vec<(f32, f32)>> {
    use crate::model::element::shape::Shape;
    match shape {
        Shape::Rect(_) | Shape::Circle(_) | Shape::Ellipse(_) => None,
        _ => {
            // Shapes rendered natively (e.g. `line` with a solid stroke) never
            // build a bez path for painting, so convert on demand here.
            let owned;
            let bez = match bez {
                Some(bez) => bez,
                None => {
                    owned = shape.to_bez_path()?;
                    &owned
                },
            };
            let mut vertices = Vec::new();
            for el in bez.elements() {
                match el {
                    kurbo::PathEl::MoveTo(p) | kurbo::PathEl::LineTo(p) => {
                        vertices.push((p.x as f32, p.y as f32));
                    },
                    kurbo::PathEl::QuadTo(_, p) => vertices.push((p.x as f32, p.y as f32)),
                    kurbo::PathEl::CurveTo(_, _, p) => vertices.push((p.x as f32, p.y as f32)),
                    kurbo::PathEl::ClosePath => {},
                }
            }
            if vertices.len() >= 2 {
                Some(vertices)
            } else {
                None
            }
        },
    }
}

/// Render the start/mid/end markers for a shape (on top of its fill/stroke).
#[allow(clippy::too_many_arguments)]
fn emit_markers(
    shape: &crate::model::element::shape::Shape,
    bez: Option<&BezPath>,
    style: &crate::model::style::NodeStyle,
    node_xform: Transform2D<f32, (), ()>,
    viewbox_scale: (f32, f32),
    device_scale: f32,
    raster_offset: LayoutPoint,
    clip_rect: Option<LayoutRect>,
    wr: &mut DisplayListBuilder,
    sink: &RasterSink,
    defs: Defs<'_>,
) {
    let Some(refs) = &style.markers else { return };
    let Some(vertices) = shape_vertices(shape, bez) else {
        return;
    };
    let n = vertices.len();

    let stroke_width = style.stroke.as_ref().map(|s| s.width.get()).unwrap_or(1.0);

    if let Some(def) = refs.start.as_ref().and_then(|m| m.resolve(&defs.markers)) {
        let (x, y) = vertices[0];
        let (nx, ny) = vertices[1];
        emit_marker(
            def,
            x,
            y,
            nx - x,
            ny - y,
            true,
            stroke_width,
            node_xform,
            viewbox_scale,
            device_scale,
            raster_offset,
            clip_rect,
            wr,
            sink,
            defs,
        );
    }
    if let Some(def) = refs.mid.as_ref().and_then(|m| m.resolve(&defs.markers)) {
        for i in 1..n - 1 {
            let (x, y) = vertices[i];
            let (px, py) = vertices[i - 1];
            let (nx, ny) = vertices[i + 1];
            // A mid marker is oriented along the bisector of the incoming and
            // outgoing segment directions, not merely the outgoing direction.
            let in_angle = tangent_angle_deg(x - px, y - py);
            let out_angle = tangent_angle_deg(nx - x, ny - y);
            let angle = bisecting_angle_deg(in_angle, out_angle).to_radians();
            let (sine, cosine) = angle.sin_cos();
            emit_marker(
                def,
                x,
                y,
                cosine,
                sine,
                false,
                stroke_width,
                node_xform,
                viewbox_scale,
                device_scale,
                raster_offset,
                clip_rect,
                wr,
                sink,
                defs,
            );
        }
    }
    if let Some(def) = refs.end.as_ref().and_then(|m| m.resolve(&defs.markers)) {
        let (x, y) = vertices[n - 1];
        let (px, py) = vertices[n - 2];
        emit_marker(
            def,
            x,
            y,
            x - px,
            y - py,
            false,
            stroke_width,
            node_xform,
            viewbox_scale,
            device_scale,
            raster_offset,
            clip_rect,
            wr,
            sink,
            defs,
        );
    }
}

/// Place a single marker at `(x, y)`, oriented along `(tangent_x, tangent_y)`.
#[allow(clippy::too_many_arguments)]
fn emit_marker(
    def: &MarkerDef,
    x: f32,
    y: f32,
    tangent_x: f32,
    tangent_y: f32,
    is_start: bool,
    stroke_width: f32,
    node_xform: Transform2D<f32, (), ()>,
    viewbox_scale: (f32, f32),
    device_scale: f32,
    raster_offset: LayoutPoint,
    clip_rect: Option<LayoutRect>,
    wr: &mut DisplayListBuilder,
    sink: &RasterSink,
    defs: Defs<'_>,
) {
    let unit_factor = match def.marker_units {
        MarkerUnits::StrokeWidth => stroke_width,
        MarkerUnits::UserSpaceOnUse => 1.0,
    };
    let (vb_w, vb_h) = match &def.view_box {
        Some(vb) => (vb.width.get(), vb.height.get()),
        None => (def.marker_width, def.marker_height),
    };
    if vb_w <= 0.0 || vb_h <= 0.0 {
        return;
    }
    let scale_x = def.marker_width * unit_factor / vb_w;
    let scale_y = def.marker_height * unit_factor / vb_h;

    let angle = match &def.orient {
        MarkerOrient::Auto => tangent_angle_deg(tangent_x, tangent_y),
        MarkerOrient::AutoStartReverse => {
            let a = tangent_angle_deg(tangent_x, tangent_y);
            if is_start { a + 180.0 } else { a }
        },
        MarkerOrient::Angle(a) => *a,
    };

    // marker viewBox coords → shape local coords:
    //   T(vertex) · R(angle) · S(sx,sy) · T(-refX,-refY)
    let marker_local: Transform2D<f32, (), ()> =
        Transform2D::<f32, (), ()>::translation(-def.ref_x, -def.ref_y)
            .then(&Transform2D::<f32, (), ()>::scale(scale_x, scale_y))
            .then(&rotation_matrix(angle))
            .then(&Transform2D::<f32, (), ()>::translation(x, y));

    // Compose with the shape's accumulated node transform.
    let full_xform = marker_local.then(&node_xform);

    def.root.for_each_shape_leaf(&mut |m_shape, m_style| {
        if !m_style.is_visible() {
            return;
        }
        let Some(bez) = m_shape.to_bez_path() else {
            return;
        };
        rasterize_bez(
            &bez,
            m_style.fill.as_ref(),
            m_style.stroke.as_ref(),
            m_style.opacity.get(),
            &raster_offset,
            viewbox_scale,
            device_scale,
            full_xform,
            non_scaling_stroke_style(m_style),
            clip_rect,
            &[],
            wr,
            sink,
            None,
            m_shape.path_length(),
            defs,
            color_interpolation_of_style(m_style),
            false,
        );
    });
}

/// Angle (degrees) of a direction vector, falling back to 0 for a zero vector.
fn tangent_angle_deg(dx: f32, dy: f32) -> f32 {
    dy.atan2(dx).to_degrees()
}

/// Angle (degrees) bisecting the incoming and outgoing segment directions.
fn bisecting_angle_deg(in_angle: f32, out_angle: f32) -> f32 {
    let mut in_angle = in_angle;
    // Keep the two angles continuous (avoid wrapping artifacts at ±180°).
    let diff = in_angle - out_angle;
    if diff > 180.0 || diff <= -180.0 {
        in_angle += 360.0;
    }
    (in_angle + out_angle) / 2.0
}

/// Clockwise rotation matrix (SVG y-down) by `angle_deg` degrees.
fn rotation_matrix(angle_deg: f32) -> Transform2D<f32, (), ()> {
    let (s, c) = angle_deg.to_radians().sin_cos();
    Transform2D::new(c, s, -s, c, 0.0, 0.0)
}

/// Push a filter stacking context. Returns `true` if one was pushed (caller must pop).
fn push_filter_context(
    filter_ops: &Option<FilterOps>,
    spatial_id: SpatialId,
    clip_chain_id: ClipChainId,
    wr: &mut DisplayListBuilder,
) -> bool {
    let Some(ops) = filter_ops else { return false };
    wr.push_stacking_context(
        spatial_id,
        PrimitiveFlags::default(),
        clip_chain_option(clip_chain_id),
        TransformStyle::Flat,
        MixBlendMode::Normal,
        &ops.ops,
        &ops.datas,
        RasterSpace::Screen,
        StackingContextFlags::empty(),
        None,
    );
    true
}

// ======================= Non-Geometric Rendering =======================

/// WebRender's glyph-rasterization limit (`wr_glyph_rasterizer::FONT_SIZE_LIMIT`).
/// `push_text` rasterizes any glyph whose device font size exceeds this at
/// 320 px and upscales it, which magnifies the antialiasing into visible
/// banding. Text larger than this is instead outlined and rasterized via the
/// vello CPU path, which stays solid at any size.
const WR_FONT_SIZE_LIMIT: f32 = 320.0;

/// Emit a leaf element (text, image) with filter and mask support.
fn emit_leaf<T: crate::render::renderer::Render>(
    item: &T,
    node: &SvgNode,
    cur_origin: &LayoutPoint,
    cur_spatial_id: SpatialId,
    clip_chain_id: ClipChainId,
    opacity: f32,
    wr: &mut DisplayListBuilder,
    params: &EffectParams,
    viewbox_scale: (f32, f32),
    device_scale: f32,
    raster_offset: LayoutPoint,
    clip_rect: Option<LayoutRect>,
    node_xform: Transform2D<f32, (), ()>,
    sink: &RasterSink,
    defs: Defs<'_>,
) {
    if !node.style.is_visible() {
        return;
    }

    // Apply filter stacking context if filter ops are present.
    let pushed_filter = push_filter_context(params.filter_ops, cur_spatial_id, clip_chain_id, wr);

    // Text is rasterized through its glyph outlines (the vello CPU path) in two
    // cases:
    //   1. A raster (luminance/alpha) mask must be multiplied into the
    //      content's alpha at raster time, the same way `emit_shape` does it
    //      via `rasterize_bez` — `push_text` cannot do that.
    //   2. The font size exceeds WebRender's glyph-rasterization limit, where
    //      `push_text` would rasterize the glyph at 320 px and upscale it,
    //      banding the antialiasing; outlining and rasterizing it directly
    //      stays solid at any size.
    // Images have no CPU-side pixels (they live only as a WebRender
    // `ImageKey`), so a raster mask on an image cannot be applied and falls
    // through to unmasked native rendering below.
    let alpha_mask = match &params.mask {
        Some(ResolvedMask::Raster(raster)) => Some(raster.as_ref()),
        _ => None,
    };
    let huge_font = matches!(&node.tag, SvgTag::Text(span) if span.font_size > WR_FONT_SIZE_LIMIT);
    // `push_text` takes a single color, so a gradient fill cannot be painted
    // through it. Rasterize the glyph outlines instead, letting the path
    // pipeline map the gradient over the text's bounding box.
    let gradient_fill = node
        .style
        .fill
        .as_ref()
        .and_then(|fill| fill.paint_server.as_ref())
        .and_then(|paint| defs.resolve_paint_server(paint))
        .is_some_and(|paint| matches!(paint, PaintServer::Gradient(_)));
    // A stroke on text is rendered by stroking the glyph outline path
    // (`rasterize_bez`), the same way Chrome/Skia does. This matches a centered
    // path stroke far better than the per-segment WebRender fallback and also
    // supports gradient strokes, which `push_text` cannot express. Runs with
    // per-glyph rotation or horizontal scaling are excluded because
    // `text_to_bez_path` does not apply those transforms.
    let stroked_text = node
        .style
        .stroke
        .as_ref()
        .and_then(|stroke| stroke.paint_server.as_ref())
        .is_some();
    let outline_simple = matches!(
        &node.tag,
        SvgTag::Text(span)
            if !span.rotate.iter().any(|a| *a != 0.0) && span.glyph_hscale == 1.0
    );
    let text_bez = match &node.tag {
        SvgTag::Text(span)
            if alpha_mask.is_some() ||
                huge_font ||
                gradient_fill ||
                (stroked_text && outline_simple) =>
        {
            text_to_bez_path(span)
        },
        _ => None,
    };
    if let Some(bez) = text_bez {
        let mut style = node.style.clone();
        style.opacity = Opacity::new(opacity);
        rasterize_bez(
            &bez,
            style.fill.as_ref(),
            style.stroke.as_ref(),
            style.opacity.get(),
            &raster_offset,
            viewbox_scale,
            device_scale,
            node_xform,
            non_scaling_stroke_style(&style),
            clip_rect,
            params.complex_clips,
            wr,
            sink,
            alpha_mask,
            None,
            defs,
            color_interpolation_of_style(&style),
            true,
        );
        if pushed_filter {
            wr.pop_stacking_context();
        }
        return;
    }

    let effective_clip = match &params.mask {
        Some(ResolvedMask::Clips(clips)) => clips.first().map(|m| m.chain).unwrap_or(clip_chain_id),
        _ => clip_chain_id,
    };

    // Fold the accumulated group opacity into the leaf's own style (the same
    // way `emit_shape` does) so text/image paint bakes it into alpha.
    let mut style = node.style.clone();
    style.opacity = Opacity::new(opacity);

    let mut ctx = RenderContext::new(
        &style,
        *cur_origin,
        cur_spatial_id,
        effective_clip,
        &mut *wr,
        (1.0, 1.0),
        viewbox_scale,
        device_scale,
        raster_offset,
        sink,
        defs,
    );
    item.render(&mut ctx);

    if pushed_filter {
        wr.pop_stacking_context();
    }
}

// ======================= Child Traversal =======================

/// Recurse into a node's children, skipping `<defs>` containers.
#[allow(clippy::too_many_arguments)]
fn recurse_children(
    node: &SvgNode,
    cur_origin: &LayoutPoint,
    cur_spatial_id: SpatialId,
    clip_chain: ClipChainId,
    accumulated_scale: (f32, f32),
    group_opacity: f32,
    wr: &mut DisplayListBuilder,
    viewbox_scale: (f32, f32),
    device_scale: f32,
    raster_offset: LayoutPoint,
    clip_rect: Option<LayoutRect>,
    node_xform: Transform2D<f32, (), ()>,
    sink: &RasterSink,
    inherited_mask: Option<ResolvedMask>,
    inherited_complex_clips: &[ComplexClip],
    defs: Defs<'_>,
) {
    // <defs> and <symbol> children are only rendered when referenced
    // via <use>, never directly during tree traversal.
    if matches!(
        &node.tag,
        SvgTag::Container(Container::Defs | Container::Symbol)
    ) {
        return;
    }
    for child in &node.children {
        render_node(
            child,
            cur_origin,
            cur_spatial_id,
            clip_chain,
            wr,
            accumulated_scale,
            group_opacity,
            viewbox_scale,
            device_scale,
            raster_offset,
            clip_rect,
            node_xform,
            sink,
            inherited_mask.clone(),
            inherited_complex_clips,
            defs,
        );
    }
}

// ======================= ViewBox Math =======================

/// Compute the viewBox → viewport scale and translation.
/// Returns `(scale_x, scale_y, offset_x, offset_y)`.
pub(crate) fn compute_viewbox_transform(
    vb_w: f32,
    vb_h: f32,
    vp_w: f32,
    vp_h: f32,
    ar: Option<&AspectRatio>,
) -> (f32, f32, f32, f32) {
    if vb_w <= 0.0 || vb_h <= 0.0 {
        return (1.0, 1.0, 0.0, 0.0);
    }
    // No `preserveAspectRatio` specified → SVG spec default `xMidYMid meet`.
    // (Explicit `preserveAspectRatio="none"` is represented as
    // `Some(AspectRatio { align: AspectAlign::None, .. })`, which is distinct.)
    let ar = ar.copied().unwrap_or_default();
    if matches!(ar.align, AspectAlign::None) {
        return (vp_w / vb_w, vp_h / vb_h, 0.0, 0.0);
    }
    let s = match ar.meet_or_slice {
        MeetOrSlice::Meet => (vp_w / vb_w).min(vp_h / vb_h),
        MeetOrSlice::Slice => (vp_w / vb_w).max(vp_h / vb_h),
    };
    let ex = vp_w - vb_w * s;
    let ey = vp_h - vb_h * s;
    let ax = match ar.align {
        AspectAlign::XMinYMin | AspectAlign::XMinYMid | AspectAlign::XMinYMax => 0.0,
        AspectAlign::XMidYMin | AspectAlign::XMidYMid | AspectAlign::XMidYMax => 0.5,
        _ => 1.0,
    };
    let ay = match ar.align {
        AspectAlign::XMinYMin | AspectAlign::XMidYMin | AspectAlign::XMaxYMin => 0.0,
        AspectAlign::XMinYMid | AspectAlign::XMidYMid | AspectAlign::XMaxYMid => 0.5,
        _ => 1.0,
    };
    (s, s, ex * ax, ey * ay)
}
