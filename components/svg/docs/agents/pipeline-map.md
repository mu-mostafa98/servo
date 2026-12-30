# Servo SVG pipeline map

One page of shared orientation for agents and humans. Read this once before
tracing code — it tells you where each SVG property lives instead of making you
grep for it. For machine-readable lookup use `property-map.json` and `element-map.json`
(`lookup.py property/element`).

## Data flow (who does what)

```
DOM (html5ever, script/dom/svg/*)
  └─> style resolution: Stylo (components/style) computes CSS values
        + presentation attributes are synthesized in
          components/script/dom/svg/svgelement.rs (including var()/env()/attr())
        + bridged into the SVG model in components/layout/svg/style/*
  └─> layout: components/layout/svg  builds the servo_svg model from the DOM
        (geometry, style, defs, text, viewBox resolution)
  └─> model:  components/svg/model  (the immutable SVG scene graph)
  └─> render: components/svg/render  tessellates + paints
        ├─> native WebRender path (most shapes, fills, strokes, text)
        ├─> vello path (CPU raster fallback: diagonal linear gradients and
        │   some filters; normalized objectBoundingBox projection is preserved)
        └─> optional Skia path (compile-time feature `svg-skia`, skia branch)
```

Two crates to change, in order:
1. `components/layout/svg` (cargo: `servo-layout`) — **why** the model is wrong.
2. `components/svg` (cargo: `servo-svg`) — **how** it is drawn.

The whole engine is behind the pref `layout_servo_svg_enabled` (the harness
always passes it; never change its default).

## Property → where it lives

Columns: **resolve** = layout/svg file that reads/parses the attribute or computed
value; **render** = components/svg file that draws it. Paths are relative to the
Servo repo root.

### Paint: fill / stroke
| Property | Resolve | Render |
|---|---|---|
| `fill` | `components/layout/svg/style/fill.rs` (`apply_fill_presentation_attrs`) | `components/svg/render/renderer/fill.rs` |
| `fill-opacity` | `components/layout/svg/style/fill.rs` | `components/svg/render/renderer/fill.rs` |
| `fill-rule` | `components/layout/svg/style/fill.rs` | `components/svg/render/renderer/fill.rs` (tessellation winding) |
| `stroke` | `components/layout/svg/style/stroke.rs` (`apply_stroke_presentation_attrs`) | `components/svg/render/renderer/stroke.rs` |
| `stroke-width` | `components/layout/svg/style/stroke.rs` | `components/svg/render/renderer/stroke.rs` |
| `stroke-opacity` | `components/layout/svg/style/stroke.rs` | `components/svg/render/renderer/stroke.rs` |
| `stroke-linecap` | `components/layout/svg/style/stroke.rs` | `components/svg/render/renderer/stroke.rs` |
| `stroke-linejoin` | `components/layout/svg/style/stroke.rs` | `components/svg/render/renderer/stroke.rs` |
| `stroke-miterlimit` | `components/layout/svg/style/stroke.rs` | `components/svg/render/renderer/stroke.rs` |
| `stroke-dasharray` | `components/layout/svg/style/stroke.rs` | `components/svg/render/renderer/stroke.rs` |
| `stroke-dashoffset` | `components/layout/svg/style/stroke.rs` | `components/svg/render/renderer/stroke.rs` |
| `paint-order` | `components/layout/svg/primitives/paint.rs` (`parse_paint_order`) + `style/mod.rs` | `components/svg/render/renderer/util.rs` |
| `color` | `components/layout/svg/primitives/paint.rs` (`parse_css_color_or_current`) | `components/svg/render/renderer/fill.rs` (via `currentColor`) |

### Geometry / positioning
| Property | Resolve | Render |
|---|---|---|
| `cx` `cy` `r` | `components/layout/svg/primitives/geometry.rs` (`build_shape`) | `components/svg/render/renderer/circle.rs` |
| `rx` `ry` | `components/layout/svg/primitives/geometry.rs` | `components/svg/render/renderer/ellipse.rs`, `rect.rs` |
| `x` `y` | `components/layout/svg/primitives/geometry.rs` (shapes/svg/use/image) | per-shape renderer |
| `width` `height` | `components/layout/svg/primitives/geometry.rs` | per-shape renderer |
| `x1` `y1` `x2` `y2` (line) | `components/layout/svg/primitives/geometry.rs` | `components/svg/render/renderer/line.rs` |
| `x1` `y1` `x2` `y2` (linearGradient) | `components/layout/svg/defines/gradient.rs` | `components/svg/render/renderer/gradient.rs` |
| `transform` `translate` `rotate` `scale` | `components/layout/svg/primitives/transforms.rs` | `components/svg/render/renderer/transform.rs` (root `<svg>` CSS transform is applied by the outer layout box) |
| `viewBox` `preserveAspectRatio` | `components/layout/svg/builder/resolve.rs` | (affects all geometry) |

### CSS features / paint details
| Property/feature | Resolve | Render |
|---|---|---|
| CSS custom properties `var()/env()/attr()` in presentation attrs, inline style, class rules | `components/script/dom/svg/svgelement.rs` (`synthesize_presentational_hints`), `components/layout/svg/primitives/css.rs`, `style/mod.rs` | computed values flow through `NodeStyle` to renderers |
| `currentColor` | `components/layout/svg/primitives/paint.rs` + Stylo computed `color` | renderers via resolved paint |
| `transition` / CSS animations on SVG paint props | Stylo computed values + CSS invalidation/rebuild | `components/svg/docs/incremental-updates.md`; e.g. `renderer/stroke.rs` |
| thick ellipse/circle stroke inner contour | `components/svg/render/renderer/stroke.rs` (`stroke_rect` ring branch; solid and gradient) | Skia-compatible inner hole radius `half - radius` for full ellipses; rounded rects use stroke-width deflation |

### Text
| Property | Resolve | Render |
|---|---|---|
| `text-anchor` | `components/layout/svg/primitives/text.rs` + `builder/text.rs` | `components/svg/render/renderer/text.rs` |
| `dominant-baseline` | `components/layout/svg/primitives/text.rs` | `components/svg/render/renderer/text.rs` |
| `dx` `dy` `rotate` | `components/layout/svg/builder/text.rs` | `components/svg/render/renderer/text.rs` |
| `direction` | Stylo computed value (bidi) | `components/svg/render/renderer/text.rs` |
| `font-family/size/style/weight/stretch` | Stylo computed value, read in `style/mod.rs` | `components/svg/render/renderer/text.rs` |
| `letter-spacing` `word-spacing` | Stylo computed value | `components/svg/render/renderer/text.rs` |

### Gradients & paint servers
| Property | Resolve | Render |
|---|---|---|
| `stop-color` `stop-opacity` | `components/layout/svg/defines/gradient.rs` | `components/svg/render/renderer/gradient.rs` |
| `offset` (stop) | `components/layout/svg/defines/gradient.rs` | `components/svg/render/renderer/gradient.rs` |
| `gradientUnits` `spreadMethod` `gradientTransform` | `components/layout/svg/defines/gradient.rs` | `components/svg/render/renderer/gradient.rs` |
| `cx` `cy` `r` `fx` `fy` (radialGradient) | `components/layout/svg/defines/gradient.rs` | `components/svg/render/renderer/gradient.rs` |
| pattern `x` `y` `width` `height` `patternUnits` | `components/layout/svg/defines/pattern.rs` | `components/svg/render/renderer/pattern.rs` |

### Effects & masks
| Property | Resolve | Render |
|---|---|---|
| `clip-path` | `components/layout/svg/style/basic_shape.rs` + `defines/clip_path.rs` | `components/svg/render/effects/clip.rs` |
| `clip-rule` | `components/layout/svg/style/mod.rs` + `defines/clip_path.rs` | `components/svg/render/effects/clip.rs` |
| `mask` (`maskUnits` `maskContentUnits`) | `components/layout/svg/defines/mask.rs` | `components/svg/render/effects/mask.rs` |
| `filter` | `components/layout/svg/style/filter.rs` (`apply_filter_attribute`) | `components/svg/render/effects/filter.rs` |
| marker `markerWidth/Height` `refX/refY` `orient` `markerUnits` | `components/layout/svg/defines/marker.rs` | `components/svg/render/traversal.rs` |

### Render hints & presentation
| Property | Resolve | Render |
|---|---|---|
| `color-interpolation` | `components/layout/svg/style/mod.rs` | `components/svg/render/renderer/util.rs`, `gradient.rs` |
| `color-rendering` | `components/layout/svg/style/mod.rs` | `components/svg/render/renderer/gradient.rs` |
| `shape-rendering` | `components/layout/svg/style/mod.rs` | `components/svg/render/tessellator.rs`, `stroke.rs` |
| `vector-effect` | Stylo computed value | `components/svg/render/renderer/util.rs` (`non-scaling-stroke`) |
| `opacity` | Stylo computed value | `components/svg/render/effects/group.rs` |
| `visibility` `display` | Stylo computed value | `components/svg/render/traversal.rs` (skip subtree) |

## Gotchas that repeatedly cost agents time

- `layout_servo_svg_enabled` is runtime-only; the whole SVG path is dead unless it is on.
- Diagonal **linear gradients** use the vello CPU path (native WebRender gradient path only handles axis-aligned); the normalized projection is implemented in `renderer/gradient.rs`/`renderer/path.rs`. Check color stops/transform before assuming a rasterizer bug.
- servoshell headless `-o` needs an absolute `file:///D:/…` URL with the UPPERCASE drive letter; lowercase/relative renders a blank page.
- Text stroke is drawn from **glyph outlines** (DirectWrite `GetGlyphRunOutline`, y-down); don't negate y there.
- `clip-rule` is a Gecko-only longhand in Stylo — read it from the presentation attribute, not the computed value.
