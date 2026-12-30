# Servo SVG engine documentation

Single documentation index for `servo_svg` (`components/svg`) and its Servo
integration layer (`components/layout/svg`).

## For agents — start here
1. **Always** read or query `agents/property-map.json` first — it maps SVG
   properties/features to their layout resolve and renderer files.
   - Quick lookup for one property (without loading the whole file):
     ```bash
     python components/svg/docs/agents/lookup.py property stroke-width
     ```
2. For a specific SVG element, use `agents/element-map.json`:
   ```bash
   python components/svg/docs/agents/lookup.py element circle
   ```
3. For the full readable pipeline / property table see
   `agents/pipeline-map.md`; for failure-shape shortcuts see
   `D:/Projects/svg-auto-test/context/failure_signatures.md` (test harness).
4. Read the relevant doc below based on the task:
   - New to the engine / general changes: `architecture.md`, `integration.md`, `incremental-updates.md`, `data-model.md`.
   - Security / limits / untrusted input: `security/security.md`,
     `security/security-limits.md`, `security/security-implementation.md`,
     `security/security-issues.md`.
   - Element/attribute coverage: `features/svg-list.md`,
     `features/svg-attributes.md`, `features/svg-use-cases.md`.
   - Build/verify workflow and map lookup: `agents/quickstart.md`.

You can validate that all paths in both agent maps still exist with:
```bash
python components/svg/docs/agents/lookup.py --validate
```

> `D:/Projects/svg-auto-test/subset.md` is **test-coverage / test-generation
> scope for the harness only**. It is not a restriction on what an agent may
> fix in the SVG engine.

## Document status
| File | Audience | Status |
|---|---|---|
| `architecture.md` | humans + agents | authoritative overview |
| `data-model.md` | humans + agents | authoritative model diagrams |
| `integration.md` | humans + agents | authoritative layout/DOM integration |
| `incremental-updates.md` | humans + agents | authoritative cache/invalidation notes |
| `features/svg-list.md` | humans + agents | reference (coverage matrix) |
| `features/svg-attributes.md` | humans + agents | reference (attribute mechanisms) |
| `features/svg-use-cases.md` | humans + agents | reference (usage contexts) |
| `security/security.md` | humans + agents | authoritative threat model |
| `security/security-issues.md` | humans + agents | reference (attack catalog) |
| `security/security-limits.md` | humans + agents | authoritative guard table |
| `security/security-implementation.md` | humans + agents | authoritative implementation map |
| `agents/property-map.json` | agents + tooling | machine-readable source of truth (priority) |
| `agents/element-map.json` | agents + tooling | machine-readable element map |
| `agents/pipeline-map.md` | humans + agents | readable property→file table |
| `agents/quickstart.md` | humans + agents | build/verify/key lookup commands |
| `archive/filter-remaining-todo.md` | humans | historical handoff, may be stale |

## Reading order
1. `agents/property-map.json` / `lookup.py` — find the files for the property/feature.
2. `architecture.md` — how the engine is structured.
3. `integration.md` + `incremental-updates.md` — how layout feeds and invalidates it.
4. `data-model.md` — exact model types.
5. Security docs when touching limits/parsing/renderer hardening.
6. `features/*` when checking coverage/attribute mechanisms.
