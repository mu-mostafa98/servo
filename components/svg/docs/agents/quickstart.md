# Servo SVG agent quickstart

## Fast lookup (start here)
From the Servo repo root:

```bash
python components/svg/docs/agents/lookup.py property stroke-width
python components/svg/docs/agents/lookup.py element circle
python components/svg/docs/agents/lookup.py family filter
python components/svg/docs/agents/lookup.py list
python components/svg/docs/agents/lookup.py --validate
```

- **Always check `property-map.json` first** for any SVG property/feature task.
  Use `lookup.py property <name>` for one property, or read the JSON when the
  task spans multiple properties/families.
- Use `element-map.json` (`lookup.py element <tag>`) when the task is element
  specific; `fe*` resolves filter primitives to the shared filter files.
- The full maps are small; `lookup.py` just avoids loading unrelated entries and
  prints the relevant resolve/render paths.

## Build / test
Main branch (`servo-svg-0.8.0-internal-1.8.0`):
```bash
./mach build -p servoshell
cargo test -p servo-svg --lib
```

Skia branch (`servo-svg-0.8.0-internal-1.8.0-skia`): Skia is compile-time gated:
```bash
./mach build --features svg-skia   # Skia enabled
./mach build -p servoshell         # Skia disabled (vello path)
```

Auto-test / baselines (in `D:/Projects/svg-auto-test`):
```bash
python svgwb.py suite
python svgwb.py sync-new --jobs 8
python svgwb.py check
python tools/subset_coverage.py   # test-generation coverage report (subset.md)
```

## Important constraints
- `layout_servo_svg_enabled` defaults to false; never change its default.
- Do not fix issues in the deprecated legacy resvg/tiny-skia path.
- Do not push unless explicitly asked; local commits only.
- Keep security limits from `docs/security/security-limits.md` intact.
- The auto-test `subset.md` is for test coverage/generation only, not an agent
  work restriction.

## Reading by task
- Pipeline/DOM/style integration: `../architecture.md`, `../integration.md`,
  `../incremental-updates.md`, `../data-model.md`.
- Security/DoS/untrusted input: `../security/security.md`,
  `../security/security-limits.md`, `../security/security-implementation.md`.
- Attribute/element coverage: `../features/svg-attributes.md`,
  `../features/svg-list.md`, `../features/svg-use-cases.md`.
