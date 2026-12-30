#!/usr/bin/env python3
"""Lookup helper for the Servo SVG agent maps.

Examples (run from the Servo repo root):
    python components/svg/docs/agents/lookup.py property stroke-width
    python components/svg/docs/agents/lookup.py element circle
    python components/svg/docs/agents/lookup.py family filter
    python components/svg/docs/agents/lookup.py list
    python components/svg/docs/agents/lookup.py --validate

Only the relevant entry is printed, so an agent does not need to load the whole
JSON map for a single property or element. Use --validate after editing maps.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[3]
PROPERTY_MAP = HERE / "property-map.json"
ELEMENT_MAP = HERE / "element-map.json"


def load(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def norm_property(name: str) -> str:
    return name.strip().replace("_", "-")


def property_entry(name: str) -> dict | None:
    pm = load(PROPERTY_MAP)
    props = pm.get("properties", {})
    key = norm_property(name)
    lookup = {k.lower(): k for k in props}
    exact = lookup.get(key.lower())
    if exact is None:
        return None
    family = props[exact]
    meta = pm.get("families", {}).get(family, {})
    return {
        "property": exact,
        "family": family,
        "label": meta.get("label", family),
        "hint": meta.get("hint"),
        "resolve": meta.get("resolve", []),
        "render": meta.get("render", []),
        "docs": pm.get("docs", {}),
    }


def element_entry(name: str) -> dict | None:
    em = load(ELEMENT_MAP)
    elements = em.get("elements", {})
    lookup = {k.lower(): k for k in elements}
    key = name.strip().lower()
    if key.startswith("fe") and key not in lookup:
        key = "fe*"
    exact = lookup.get(key)
    if exact is None:
        return None
    entry = dict(elements[exact])
    entry["element"] = exact
    entry.setdefault("docs", em.get("docs", {}))
    return entry


def family_entry(slug: str) -> dict | None:
    pm = load(PROPERTY_MAP)
    meta = pm.get("families", {}).get(slug)
    if meta is None:
        return None
    return {"family": slug, **meta}


def validate() -> int:
    errors: list[str] = []
    for map_path in (PROPERTY_MAP, ELEMENT_MAP):
        if not map_path.exists():
            errors.append(f"missing map: {map_path}")
            continue
        data = load(map_path)
        stack = [data]
        while stack:
            value = stack.pop()
            if isinstance(value, dict):
                for k, v in value.items():
                    if k in ("resolve", "render", "parse", "build") and isinstance(v, list):
                        for rel in v:
                            if not (REPO_ROOT / rel).exists():
                                errors.append(f"{map_path.name}: missing path {rel}")
                    elif k == "docs" and isinstance(v, str):
                        p = v if Path(v).is_absolute() else REPO_ROOT / v
                        if not p.exists():
                            errors.append(f"{map_path.name}: missing docs path {v}")
                    elif k == "docs" and isinstance(v, list):
                        for rel in v:
                            if not (REPO_ROOT / rel).exists():
                                errors.append(f"{map_path.name}: missing docs path {rel}")
                    elif isinstance(v, (dict, list)):
                        stack.append(v)
            elif isinstance(value, list):
                stack.extend(x for x in value if isinstance(x, (dict, list)))
    if errors:
        print("\n".join(errors))
        print(f"FAILED: {len(errors)} broken map path(s)")
        return 1
    print("OK: all map paths exist")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--validate", action="store_true")
    sub = ap.add_subparsers(dest="cmd")
    p = sub.add_parser("property")
    p.add_argument("names", nargs="+")
    e = sub.add_parser("element")
    e.add_argument("names", nargs="+")
    f = sub.add_parser("family")
    f.add_argument("slugs", nargs="+")
    sub.add_parser("list")
    args = ap.parse_args()
    if args.validate:
        return validate()
    if args.cmd == "property":
        for name in args.names:
            print(json.dumps(property_entry(name) or {"error": f"unknown property: {name}"}, indent=2))
    elif args.cmd == "element":
        for name in args.names:
            print(json.dumps(element_entry(name) or {"error": f"unknown element: {name}"}, indent=2))
    elif args.cmd == "family":
        for slug in args.slugs:
            print(json.dumps(family_entry(slug) or {"error": f"unknown family: {slug}"}, indent=2))
    elif args.cmd == "list":
        pm = load(PROPERTY_MAP)
        em = load(ELEMENT_MAP)
        print(
            json.dumps(
                {
                    "families": list(pm.get("families", {}).keys()),
                    "elements": list(em.get("elements", {}).keys()),
                    "properties": sorted(pm.get("properties", {}).keys()),
                },
                indent=2,
            )
        )
    else:
        ap.print_help()
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
