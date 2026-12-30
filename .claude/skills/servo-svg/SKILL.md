---
name: servo-svg
description: Use when working on Servo's SVG engine (servo-svg, components/layout/svg, SVG rendering, SVG CSS features such as custom properties/transforms/transitions, gradients, filters, masks, clip paths, markers, hit testing, security limits, or debugging SVG golden/actual diffs). Provides property/element-to-file maps, documentation index, and build/verify workflow.
---

# Servo SVG engine

## Priority 1 — start with the maps
Always check the property map before exploring code for any SVG task:

- **`components/svg/docs/agents/property-map.json`** — maps SVG properties/features to layout resolve files and renderer files. For a task touching one property, query it directly instead of loading everything:
  ```bash
  python components/svg/docs/agents/lookup.py property stroke-width
  ```
  Use the full JSON when the task spans multiple properties or families.
- **`components/svg/docs/agents/element-map.json`** — maps SVG elements (`circle`, `rect`, `path`, `text`, `linearGradient`, `filter`, `mask`, `use`, …) to parse/build/render files:
  ```bash
  python components/svg/docs/agents/lookup.py element circle
  ```
- `python components/svg/docs/agents/lookup.py family fill` prints one family's resolve/render paths; `--validate` checks every mapped path still exists.

## Documentation index — read only what the task needs
Location: `components/svg/docs/`

| Document | Read when |
|---|---|
| `README.md` | brief index/status of all docs |
| `agents/quickstart.md` | build/test commands, constraints, fast lookups |
| `agents/pipeline-map.md` | human-readable property→file table and pipeline data flow |
| `architecture.md` | engine overview, design, scope, public API |
| `data-model.md` | model type/class diagrams (`components/svg/model`) |
| `integration.md` | `components/layout/svg` DOM/style→SvgTree integration |
| `incremental-updates.md` | subtree cache, damage propagation, animation invalidation |
| `security/security.md` + `security-limits.md` + `security-implementation.md` + `security-issues.md` | security hardening, DoS limits, untrusted input, attack catalog |
| `features/svg-list.md`, `svg-attributes.md`, `svg-use-cases.md` | element/attribute support and mechanisms |
| `archive/filter-remaining-todo.md` | historical filter handoff — may be stale; verify against code |

For auto-test failures also see `D:/Projects/svg-auto-test/context/failure_signatures.md`.

## Rules
- `layout_servo_svg_enabled` defaults to false — never change its default.
- Do not touch the deprecated legacy resvg/tiny-skia path.
- Do not push unless explicitly asked.
- `D:/Projects/svg-auto-test/subset.md` is **test-coverage/test-generation scope only**, not an agent restriction.

## Build / verify
- Main: `./mach build -p servoshell`; unit tests: `cargo test -p servo-svg --lib`.
- Skia branch: `./mach build --features svg-skia` (Skia enabled) or `./mach build -p servoshell` (Skia disabled).
- Auto-test tool: `cd D:/Projects/svg-auto-test; python svgwb.py check` / `sync-new`.
