# Skia Path API for `path`, `polygon`, and `polyline`

Reference for using Skia the way Chrome/Blink does for SVG path geometry.

## Source of truth

- Blink/Chromium checkout: `D:\Projects\blink`
- Skia checkout: `D:\Projects\skia`
- Chromium pins `skia_revision = baf1231c43cc9c1613702698ea64b33ba5d9c9aa`
  in `D:\Projects\blink\DEPS:340`
- Local Skia HEAD is `baf1231`, so the headers below are the exact revision
  Chrome compiles against.

---

## Table 1 — Skia APIs Chrome uses for path / polygon / polyline

Every row in this table is required for Chrome-equivalent rendering of
`<path>`, `<polygon>`, and `<polyline>`. The `clipPath` row is included
because `<clipPath>` geometry is built from the same path/polygon/polyline
APIs and then applied with `SkCanvas::clipPath`.

| API | Used for |
|---|---|
| `SkPathBuilder::moveTo` / `lineTo` | polygon/polyline points; path `M`/`L` |
| `SkPathBuilder::quadTo` / `cubicTo` | path `Q`/`T`, `C`/`S` |
| `SkPathBuilder::arcTo` | path `A` (SVG elliptical arc) |
| `SkPathBuilder::close` | path `Z`; polygon close |
| `SkPathBuilder::detach` | finish the path |
| `SkPathBuilder::setFillType` + `SkPathFillType` (`kWinding`/`kEvenOdd`) | `fill-rule` |
| `SkPath::getFillType` / `setFillType` | temporary winding rule at draw time |
| `SkPath::isEmpty` | skip empty fill/stroke |
| `SkPaint::setStyle` (`kFill_Style`/`kStroke_Style`) | fill vs stroke |
| `SkPaint::setStrokeWidth` / `setStrokeCap` / `setStrokeJoin` / `setStrokeMiter` | stroke geometry |
| `SkPaint::setPathEffect` + `SkDashPathEffect::Make` | `stroke-dasharray` / `stroke-dashoffset` |
| `SkCanvas::drawPath` | draw fill or stroke |
| `SkPath::getBounds` / `computeTightBounds` | layout, culling, overflow |
| `SkPath::contains` | fill hit-testing |
| `SkStrokeRec::applyToPath` | stroke expansion for hit-testing, bounds, non-scaling stroke |
| `SkPathMeasure` (`setPath`, `getLength`, `getPosTan`, `nextContour`) | `pathLength`, `<textPath>`, markers |
| `SkPathBuilder::transform` / `offset` | path/clip transforms |
| `SkCanvas::clipPath` | `clip-path` geometry built from path/polygon/polyline |

Chrome reaches some of these through Chromium's `cc::PaintFlags` and
`cc::PathEffect` wrappers, but the Skia calls above are the underlying API.

---

## Table 2 — Shared APIs (needed for painting, not path-specific)

These apply to every SVG shape; they are not part of the path geometry
pipeline.

| API | Shared use |
|---|---|
| `SkPaint::setColor` / `setColor4f` / `setAlphaf` | fill/stroke color and opacity |
| `SkPaint::setAntiAlias` | anti-aliasing (set for path stroke in `svg_shape_painter.cc:154`) |
| `SkPaint::setShader` + `SkShaders::LinearGradient` / `RadialGradient` + `SkGradient` | gradient fills/strokes |
| `SkPaint::setBlendMode` | compositing |
| `SkCanvas::save` / `restore` / `translate` / `scale` / `concat` | canvas transforms and layers |
| `SkCanvas::saveLayer` / `restore` | group opacity, masks |
| `SkSurfaces::Raster` / `getCanvas` / `readPixels` | render target, if Skia rasterizes to pixels |

---

## Table 3 — Skia APIs Chrome does **not** use for SVG path

This is where the "may not be needed" APIs belong.

| API | Why it is not in Chrome's path pipeline |
|---|---|
| `SkParsePath::FromSVGString` | Chrome parses `d` itself (`SVGPathBuilder`); it uses `SkParsePath` only for unrelated internal SVG. It is available if you want Skia to turn an SVG path string into an `SkPath` directly, but it gives no SVG path-segment DOM/apis. |
| `SkPathBuilder::addPolygon` | Convenience only; Blink loops `moveTo` + `lineTo` + `close` instead. |
| `SkPathBuilder::conicTo` | SVG path has no conic command; `arcTo` covers `A`. Skia uses conics internally for arcs. |
| `SkPath::makeTransform` / `makeOffset` | Blink uses `SkPathBuilder::transform` / `offset` instead; equivalent. |
| `SkPathBuilder::snapshot` | Blink uses `detach` for finalizing; `snapshot` is only for keeping the builder alive. |
| `SkPath::Iter` / `SkPath::RawIter` | Path traversal, not used for drawing in this pipeline. |

---

## Minimal C++ reference

```cpp
#include "include/core/SkCanvas.h"
#include "include/core/SkPaint.h"
#include "include/core/SkPath.h"
#include "include/core/SkPathBuilder.h"
#include "include/core/SkPathTypes.h"
#include "include/effects/SkDashPathEffect.h"
#include "include/utils/SkParsePath.h"

// Polygon / polyline
SkPath BuildPoly(const std::vector<SkPoint>& pts, bool close,
                 SkPathFillType rule) {
    SkPathBuilder b;
    if (!pts.empty()) {
        b.moveTo(pts[0]);
        for (size_t i = 1; i < pts.size(); ++i) {
            b.lineTo(pts[i]);
        }
        if (close) {
            b.close();
        }
    }
    b.setFillType(rule);
    return b.detach();
}

// SVG <path d="...">
SkPath BuildPath(const char* d, SkPathFillType rule) {
    auto path = SkParsePath::FromSVGString(d);
    SkPath result = path ? *path : SkPath();
    result.setFillType(rule);
    return result;
}

void Draw(SkCanvas* canvas, const SkPath& path, bool stroke, float width) {
    SkPaint paint;
    paint.setAntiAlias(true);
    paint.setColor(SK_ColorBLACK);

    if (stroke) {
        paint.setStyle(SkPaint::kStroke_Style);
        paint.setStrokeWidth(width);
        paint.setStrokeCap(SkPaint::kRound_Cap);    // butt/square/round
        paint.setStrokeJoin(SkPaint::kMiter_Join);  // miter/round/bevel
        paint.setStrokeMiter(4.0f);

        // Optional dashes:
        // SkScalar intervals[] = {10, 5};
        // paint.setPathEffect(SkDashPathEffect::Make(SkSpan(intervals), 0));
    } else {
        paint.setStyle(SkPaint::kFill_Style);
    }

    canvas->drawPath(path, paint);
}
```

CPU rasterization, if pixels are needed:

```cpp
auto surface = SkSurfaces::Raster(SkImageInfo::MakeN32Premul(width, height));
SkCanvas* canvas = surface->getCanvas();
canvas->clear(SK_ColorTRANSPARENT);
canvas->drawPath(path, paint);

SkPixmap pixmap;
surface->peekPixels(&pixmap);   // pixmap.addr(), rowBytes(), info()
```

---

## What is actually required

- **Chrome-equivalent path/polygon/polyline rendering:** all of Table 1.
- **Full painting (color, gradients, clipping, opacity, render target):**
  Table 2 as well.
- **`SkParsePath`:** not needed for Chrome parity; Chrome parses `d` itself.
  Only use it if you want Skia to parse the SVG path string directly.
- **`SkPathMeasure` / `SkStrokeRec`:** needed for `pathLength`, `<textPath>`,
  markers, stroke hit-testing, and non-scaling-stroke. If the first integration
  only draws geometry, they can follow later.
- **`SkPathBuilder::addPolygon`, `conicTo`, `snapshot`, `makeTransform`:**
  convenient alternatives, not required if the builder pattern above is used.

---

## Source headers

| Header | Relevant symbols |
|---|---|
| `D:\Projects\skia\include\core\SkPathBuilder.h` | `moveTo` (174), `lineTo` (189), `quadTo` (215), `cubicTo` (336), `arcTo` (679), `close` (383), `detach` (129), `setFillType` (140), `transform` (910), `offset` (902), `addPolygon` (828) |
| `D:\Projects\skia\include\core\SkPath.h` | `getFillType` (261), `setFillType` (726), `isEmpty` (318), `contains` (1012), `getBounds` (510), `computeTightBounds` (529), `makeTransform` (638) |
| `D:\Projects\skia\include\core\SkPaint.h` | `setAntiAlias` (170), style enum (192), `setStyle` (212), `setColor` (241), `setAlphaf` (276), `setStrokeWidth` (312), `setStrokeMiter` (331), `setStrokeCap` (382), `setStrokeJoin` (392), `setShader` (422), `setBlendMode` (474), `setPathEffect` (530) |
| `D:\Projects\skia\include\core\SkCanvas.h` | `clipPath` (1111), `drawPath` (1581) |
| `D:\Projects\skia\include\core\SkStrokeRec.h` | `setStrokeStyle` (64), `setStrokeParams` (66), `applyToPath` (100) |
| `D:\Projects\skia\include\effects\SkDashPathEffect.h` | `Make` (40) |
| `D:\Projects\skia\include\core\SkPathMeasure.h` | `setPath` (40), `getLength` (45), `getPosTan` (52), `nextContour` (83) |
| `D:\Projects\skia\include\utils\SkParsePath.h` | `FromSVGString` (19) |
| `D:\Projects\skia\include\effects\SkGradient.h` | `SkShaders::LinearGradient` (146), `RadialGradient` (156) |
| `D:\Projects\skia\include\core\SkSurface.h` | `SkSurfaces::Raster` (78), `getCanvas` (289), `readPixels` (451) |

## Blink references

| File | What it shows |
|---|---|
| `third_party/blink/renderer/core/svg/svg_poly_element.cc:51-65` | polygon/polyline points -> `PathBuilder` |
| `third_party/blink/renderer/core/svg/svg_polygon_element.cc:31-33` | polygon adds `Close()` |
| `third_party/blink/renderer/core/svg/svg_polyline_element.cc:31-33` | polyline does not close |
| `third_party/blink/renderer/core/svg/svg_path_element.cc:69-82` | `<path>` -> stored `Path` |
| `third_party/blink/renderer/core/svg/svg_path_builder.cc:45-106` | path commands -> `PathBuilder` |
| `third_party/blink/renderer/core/paint/svg_shape_painter.cc:174-215` | fill rule + `DrawPath` |
| `third_party/blink/renderer/core/paint/svg_shape_painter.cc:221-251` | stroke setup + `DrawPath` |
| `third_party/blink/renderer/platform/graphics/graphics_context.cc:677-682` | `DrawPath` -> `SkCanvas::drawPath` |
| `third_party/blink/renderer/platform/geometry/stroke_data.cc:35-63` | style/width/cap/join/miter/dash |
| `third_party/blink/renderer/platform/geometry/path.cc:91-110` | fill contains |
| `third_party/blink/renderer/platform/geometry/path.cc:127-166` | stroke expansion, stroke contains, bounds |
| `third_party/blink/renderer/platform/geometry/path.cc:234-274` | path length / point-at-length |
| `third_party/blink/renderer/platform/geometry/path_builder.cc:244-247` | finalize -> `SkPathBuilder::detach` |
| `third_party/blink/renderer/platform/geometry/path_builder.cc:527-538` | wind rule -> `SkPathBuilder::setFillType` |
| `third_party/blink/renderer/platform/geometry/path_types.h:26-33` | `fill-rule` <-> `SkPathFillType` |
| `D:\Projects\blink\DEPS:340` | pinned Skia revision |
