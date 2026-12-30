# Agent instructions

For any task touching the SVG engine (`components/svg`, `components/layout/svg`,
CSS/`var()` presentation attributes, SVG transforms, rendering, filters, clip/mask,
markers, hit testing, or SVG tests/diffs):

1. Use the project skill `servo-svg` (`.claude/skills/servo-svg/SKILL.md`).
2. **Always start with the canonical property map**:
   - `components/svg/docs/agents/property-map.json` (or query it with
     `python components/svg/docs/agents/lookup.py property <name>`).
   - For an element use `components/svg/docs/agents/element-map.json`
     (`python components/svg/docs/agents/lookup.py element <tag>`).
3. Then read only the relevant doc linked from `components/svg/docs/README.md`
   (architecture, data-model, integration, incremental-updates, security, features).
4. Never change the default of `layout_servo_svg_enabled`; do not fix the legacy
   resvg/tiny-skia path; do not push unless explicitly asked.
5. `D:/Projects/svg-auto-test/subset.md` is test-coverage/test-generation scope
   for the harness only, not a restriction on engine fixes.
