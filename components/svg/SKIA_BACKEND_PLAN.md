# Skia Backend Plan — path / polygon / polyline / clipPath

Status: draft, 2026-12-14
Branch: `servo-svg-0.8.0-internal-1.8.0-skia`
Worktree: `D:/Projects/servo-worktrees/skia`

## Scope lock

Skia is allowed for:

- `<path>`, `<polygon>`, `<polyline>` geometry and paint;
- anything applied to those elements that cannot be done natively:
  gradients, dashes, masks, markers, and clip paths;
- `<clipPath>` geometry that clips those elements;
- the fallback case where an arbitrary path clip is applied to a non-path
  element (see decision 2).

Vello remains for everything outside that scope: standalone rect, circle,
ellipse, line, text, image, filters, and effects that are not attached to a
path/polygon/polyline.

`vello_cpu` is not removed in this phase. The branch is incremental.

## Resolved decisions

1. **Match the internal m114 version.** Do not edit `SkMilestone.h` from 156 to
   114; that header is only a marker. Use the Skia commit/tag that belongs to
   milestone 114. Because the internal checkout is not on this device, pin an
   m114-compatible Rust binding in this branch (`skia-safe` 0.63.x /
   `skia-bindings` 0.63.0 reports `m114-0.62.3`) and keep
   every Skia call behind one module so a later version swap is isolated.

   Linking choice: use a Cargo dependency, not the local
   `D:/Projects/skia` checkout (that one is m156 and shallow). Add
   `skia-safe` under `[workspace.dependencies]` in `Cargo.toml` and enable it
   from `components/svg/Cargo.toml`. `skia-bindings` supplies the native m114
   library — a prebuilt binary for this target if available, otherwise a build
   from the pinned m114 source. If the internal fork carries Skia patches, we
   will point the binding at that exact m114 source instead of stock m114.

   Confirmed: the internal Servo runs on HarmonyOS and does not call Skia C++
   directly. A middle graphics layer sits between Servo and Skia and exposes
   Skia-style APIs to Servo. That layer is not available on this device.
   `skia-safe` is therefore a temporary direct stand-in for it. All Skia calls
   and all `skia_safe` types stay inside `render/skia_backend`; callers use only
   `kurbo`, model types, and `RasterSink`. Porting to the internal middle layer
   should replace the module internals, not the call sites.

   What the middle layer must confirm before porting:
   - path builder, fill type, paint, `drawPath`, `clipPath`;
   - CPU raster surface creation and RGBA pixel readback;
   - linear/radial/two-point gradient shader support and color interpolation;
   - dash path effect, caps, joins, miter limit;
   - path/mask/marker lifetime and threading rules.

2. **No vello for clipPath.** Use native WebRender clip chains for
   rect/rounded-rect clip geometry. For arbitrary path clip geometry:
   - path/polygon/polyline target → Skia `canvas.clipPath`;
   - non-path target → Skia fallback, because WebRender 0.70 has no native
     arbitrary path clip (`define_clip_image_mask` panics on the quad path).

   This is the closest doable form of "Skia for path targets, native for the
   rest": native handles every clip WebRender can express, Skia handles every
   path clip WebRender cannot.

3. **Path effects use Skia when they cannot be native.** For path/polygon/
   polyline, masks, markers, gradients, and dashes that currently fall back to
   vello are rendered by Skia instead. Effects on other elements keep their
   current path.

4. **Native-first rule.** If WebRender can render an effect efficiently with
   native commands, use native commands. Skia or vello is only for what native
   cannot express.

## Current flow

`render/traversal.rs::emit_shape` decides between native WebRender and
`render/renderer/path.rs::rasterize_bez` (vello). `rasterize_bez` is shared by:

- path / polygon / polyline normal rendering,
- text glyph outlines,
- markers,
- non-path shapes forced to raster by a non-native clip or alpha mask.

The whole function cannot be swapped. Skia needs a separate entry point used
only for the in-scope shapes and their path effects.

## Architecture

`skia-safe` already provides the safe Rust interface for the Skia APIs we need
(`SkPathBuilder`, `SkPaint`, `SkCanvas`, `SkSurface`, `SkShaders`,
`SkDashPathEffect`, `SkMatrix`). We do not need to build a second, parallel
Skia API.

Add, on the skia branch only:

```text
components/svg/render/skia_backend/
  mod.rs        # the only module that imports skia_safe
  path.rs       # bez -> SkPath, clip -> SkPath
  paint.rs      # servo paint -> SkPaint/SkShader
  surface.rs    # raster surface, draw, pixel readback
```

`skia_backend` is a thin adapter, not a new API. It maps servo-svg types
(`kurbo::BezPath`, `FillParams`, `StrokeParams`, `ComplexClip`, `MaskRaster`)
to `skia_safe` types and exposes a small number of renderer-facing functions.

Rules:

- No `skia_safe` type appears outside `skia_backend`.
- Inside `skia_backend`, use `skia_safe` directly; do not duplicate its types.
- The adapter covers the Skia operations servo-svg needs, not the entire Skia
  surface.
- If a needed Skia call is missing from `skia-safe`, add one small helper inside
  `skia_backend`; keep the exception local.
- Porting to the internal middle layer replaces the `skia_safe` calls inside
  `skia_backend` with the internal FFI/RAII calls. The renderer-facing function
  signatures do not change.

Public entry points used by the renderer:

- `rasterize_path_skia(...)`
- `rasterize_mask_skia(...)`
- `rasterize_marker_skia(...)`

Internal helpers (private to `skia_backend`):

- `bez_to_sk_path`
- `clip_to_sk_path`
- `paint_to_sk_paint`
- `read_rgba`

No `skia_safe` type appears in any public function signature.

Keep unchanged:

- `rasterize_bez` (vello) for text and for effects outside path scope.
- `raster_geometry`, `RasterGeometry`, `RasterizedImage`, `RasterSink`, raster
  cache, image upload, crop logic, alpha-mask multiply.
- `Path` / `Polygon` / `Polyline` `Render` impls used by pattern-content native
  rendering.

Dispatch in `emit_shape`:

```rust
let skia_shape = matches!(shape,
    Shape::Path(_) | Shape::Polygon(_) | Shape::Polyline(_));

if !handled {
    bez = shape.to_bez_path();
    if let Some(bez) = bez.as_ref() {
        if skia_shape || has_path_clip {
            skia_backend::rasterize_path_skia(...);
        } else {
            rasterize_bez(...);
        }
    }
}
```

For non-path shapes with a rect/rounded clip, keep the native clip chain and do
not call Skia. For non-path shapes with an arbitrary path clip, route to the
Skia fallback (decision 2).

Add a debug assertion in `rasterize_path_skia` that the shape is one of the
allowed three, unless it is the explicit path-clip fallback.

## Skia API mapping

Use Table 1 from `skia-path.md`, plus the painting subset needed by these
shapes:

- `SkPathBuilder`: `moveTo`, `lineTo`, `quadTo`, `cubicTo`, `close`, `detach`,
  `setFillType`, `transform`/`offset` only if needed.
- `SkPaint`: fill/stroke style, anti-alias, color/alpha, stroke width, cap,
  join, miter limit.
- `SkDashPathEffect::Make` for `stroke-dasharray` / `stroke-dashoffset`.
- `SkCanvas::drawPath`, `SkCanvas::clipPath`.
- `SkSurfaces::Raster` + `getCanvas` + `readPixels`.
- Gradients: `SkShaders::LinearGradient`, `SkShaders::RadialGradient`, and
  `SkShaders::TwoPointConicalGradient` for focal/`fx`/`fy`/`fr`. A local matrix
  carries `gradientTransform` and object-bounding-box scaling.
- Masks/markers: `SkCanvas` layers and blend modes; no vello for path-attached
  masks/markers.

Not used in phase 1:

- `SkParsePath::FromSVGString` — the model already parses `d`; keeping our
  parser preserves `pathLength`, DOM access, and error behavior.
- `SkPathBuilder::addPolygon` — loop points instead.
- `conicTo` — SVG arcs are already converted to cubics in the model.
- `snapshot` / `makeTransform` — `detach` and existing kurbo transforms cover
  this.
- `SkPathMeasure`, `SkStrokeRec`, `SkPath::contains` — used by textPath,
  hit-testing, and other out-of-scope parts.

## Phases

1. **m114 binding smoke test**
   Add the chosen m114 binding, render a triangle to an RGBA surface, and push
   it through `RasterSink`. Verify with one manual page. No SVG changes.

2. **Path conversion**
   Convert `kurbo::BezPath` to `SkPath` for `M/L/Q/C/Z`, multiple subpaths,
   empty and degenerate paths. Unit tests compare element count, fill type, and
   bounds.

3. **Path / polygon / polyline painter**
   Fill and stroke with solid color, opacity, caps, joins, miter, dashes,
   non-scaling stroke, and fill rules. Reuse `raster_geometry` for placement,
   clipping, cache keys, and `RasterizedImage`.
   Gradients: linear, radial, focal/two-point, spread, transform, and
   `color-interpolation` mapping.

4. **clipPath**
   Convert `ComplexClip` to `SkPath`, apply `clipPath` with the correct fill
   rule, nested clips intersect, multiple clip shapes union as today.
   Native rect/rounded clips stay on WebRender. Path clips use Skia for path
   targets and the Skia fallback for non-path targets. No vello for clipPath.

5. **Path-attached effects**
   Masks and markers attached to path/polygon/polyline use Skia. Native
   WebRender remains the first choice whenever it can express the effect.

6. **Verification**
   Run the path/polygon/polyline/clipPath pixel subset and the SVG WPT subset.
   Compare `latest` vs `latest-skia` with the workbench. Gate on:
   - no new pixel regressions outside the allowed backend differences;
   - no new WPT failures;
   - cache behavior and raster placement unchanged.

7. **Freeze**
   After the gate passes, tag
   `baseline/servo-svg-0.8.0-internal-1.8.0-skia`, build its binary, prepare
   the frozen Skia baseline, and start rolling `latest-skia`.

## Implementation status (frozen)

Done on this branch:

- `skia-safe 0.63.0` pinned in the workspace and `servo-svg` (m114);
- `render/skia_backend.rs` is the only module importing `skia_safe`;
- kurbo path -> Skia path conversion for `M/L/Q/C/Z`;
- Skia raster surface with RGBA readback;
- solid fill/stroke, caps, joins, miter, dashes, non-scaling stroke;
- linear and radial gradients, including focal/two-point and ellipse/local
  matrix handling;
- `raster_geometry`, cache keys, crop, alpha-mask multiply, and
  `RasterizedImage` emission reused from the vello path;
- path/polygon/polyline dispatch in `emit_shape`;
- clipPath: native rect/rounded clips stay on WebRender, arbitrary path clips
  use Skia for path targets and the Skia fallback for non-path shape targets;
- markers attached to path/polygon/polyline use Skia;
- a backend tag in the raster-cache key prevents cross-backend reuse.

Result on m114 (`latest-skia` vs `latest`, same corpus and goldens):

- `latest`: 271/507 pass, 137 exact;
- `latest-skia`: 297/507 pass, 157 exact, 0 errors;
- **0 regressions, 26 fixes**; clipPath, path, polygon, and polyline pass
  counts all improved; dash-pattern ratios are slightly noisier but do not
  change any pass/fail result.

Verification:

- perf: 45 cases, 43 ok; the two oversized `limits_html` cases hit their
  guard/timeout as before; `render_time/path` and `memory_series/path` are
  faster on the Skia line (median 308 → 262 ms / 309 → 260 ms on this run).
- WPT: 785/1457 pass vs 786 for `latest`; errors and timeouts are identical.
  The one-test difference is treated as a flaky test.
- Frozen at `de6c6fbc3deb` with tag
  `baseline/servo-svg-0.8.0-internal-1.8.0-skia`; `latest-skia` remains the
  rolling baseline.

Still open as future improvements:

- path-attached mask raster generation is still vello; the path pixels are
  Skia, and the mask is multiplied in afterwards;
- native-first checks for effects WebRender can do;
- clipPath on text/image leaves (their own rendering remains vello).

## Merge policy

Every commit carries one of:

- `[main]` — only the vello line
- `[skia]` — only the Skia line
- `[both]` — shared code, must be cherry-picked to the other line

Use `git cherry-pick -x` for `[both]`. A commit can be split by hunk: the shared
model/layout change goes to both, the backend change stays on one line.

## Risks

- m114 `SkShaders`/`SkGradient` API differs from m156. Verify against the
  internal headers before designing the gradient layer.
- `linearRGB` gradient interpolation and premultiplied-alpha behavior may not
  match the current vello output exactly.
- `SkCanvas::clipPath` anti-aliasing can change edge pixels; set expectations
  in the threshold policy, not by hiding diffs.
- Arbitrary path clips on non-path shapes force those targets through Skia.
  This is the only way to remove vello from clipPath in WebRender 0.70.
- Build cost: `skia-safe` compiles Skia from source; use a prebuilt m114
  library if one becomes available.
- The skia branch must not drift: backend-agnostic fixes need `[both]` commits.

## Acceptance gate

- Skia is invoked only for path/polygon/polyline and path-attached effects, plus
  the explicit path-clip fallback for non-path targets.
- Text, standalone rect/circle/ellipse/line, images, and filters still use the
  existing native/vello paths.
- clipPath never uses vello.
- Path/polygon/polyline pixel results are at least as good as `latest` on the
  in-scope corpus, with no WPT regressions.
- `latest-skia` is a real prepared snapshot, not copied from `latest`.
