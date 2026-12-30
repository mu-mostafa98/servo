# Servo SVG agent notes

For SVG engine work, load the `servo-svg` skill and start with:

- `components/svg/docs/README.md` — documentation index
- `components/svg/docs/agents/property-map.json` — property/feature → resolve/render file map (priority)
- `components/svg/docs/agents/element-map.json` — SVG element → parse/build/render file map
- `python components/svg/docs/agents/lookup.py property <name>` / `element <tag>` for targeted lookup

Key rules: do not change `layout_servo_svg_enabled` default; ignore the legacy
resvg path; do not push; `svg-auto-test/subset.md` is test-coverage scope only.
