#!/usr/bin/env python3
"""License-audit cross-check (P2-097, E2.10).

Reads the audit table in `docs/models.md` (rows between the
`<!-- LICENSE-AUDIT-START -->` / `<!-- LICENSE-AUDIT-END -->`
markers) and cross-checks it against `models/registry.json`:

  1. Every registered model has an audit row with Ships? = Yes and
     the same license string as the registry entry.
  2. Every audit row with Ships? = Yes (exact — a registry model)
     has a registry entry (nothing ships unregistered). Qualified
     values such as "Yes (pack)" or "Yes (repo)" mean the asset is
     distributed with the repo or a pack, not a registry model, and
     are not subject to this rule.
  3. No copyleft license (GPL/AGPL/LGPL) ships — a copyleft row must
     say Ships? = No.
  4. No row carries an unknown license (empty, UNKNOWN, TBD).

Table columns (fixed order): Asset | License | Redistribute? |
Attribution? | Ships? | Note. The Asset cell holds the model id
for models (matching `model_id` in the registry) and the asset
name otherwise. Stdlib only; exit 0 when every check passes,
exit 1 listing each failure.

Usage: `python3 scripts/license_audit_check.py` (run from anywhere;
paths resolve against the repo root, the parent of `scripts/`).
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

START = "<!-- LICENSE-AUDIT-START -->"
END = "<!-- LICENSE-AUDIT-END -->"
COPYLEFT = ("GPL-2.0", "GPL-3.0", "AGPL-3.0", "LGPL-2.1", "LGPL-3.0")
UNKNOWN_LICENSES = ("", "UNKNOWN", "TBD", "NONE")


def parse_table(text: str) -> tuple[list[dict[str, str]], list[str]]:
    """Parse audit rows out of a models.md document.

    Returns (rows, errors): rows are dicts keyed by column name;
    errors covers missing markers / a missing or empty table.
    """
    if START not in text or END not in text:
        return [], ["license audit table markers missing from docs/models.md"]
    section = text.split(START, 1)[1].split(END, 1)[0]
    rows: list[dict[str, str]] = []
    for line in section.splitlines():
        line = line.strip()
        if not line.startswith("|"):
            continue
        cells = [c.strip() for c in line.strip("|").split("|")]
        if len(cells) < 6:
            continue
        if cells[0].lower() == "asset" or set(cells[0]) <= {"-", " "}:
            continue
        rows.append(
            {
                "asset": cells[0].strip("`"),
                "license": cells[1].strip("`"),
                "redistribute": cells[2],
                "attribution": cells[3],
                "ships": cells[4],
                "note": cells[5],
            }
        )
    if not rows:
        return [], ["license audit table has no audit rows"]
    return rows, []


def check(text: str, manifest: dict) -> list[str]:
    """Cross-check an audit table against a registry manifest.

    Returns the list of failures (empty = pass). Pure function over
    the two documents, so unit tests need no repo files.
    """
    rows, errors = parse_table(text)
    if errors:
        return errors
    by_asset = {r["asset"]: r for r in rows}
    registered = {m["model_id"]: m for m in manifest.get("models", [])}

    for model_id, entry in registered.items():
        row = by_asset.get(model_id)
        if row is None:
            errors.append(f"{model_id}: registered model has no audit row")
            continue
        if row["ships"].lower() != "yes":
            errors.append(f"{model_id}: registered model is not marked Ships? = Yes")
        if row["license"] != entry["license"]:
            errors.append(
                f"{model_id}: license mismatch — table says {row['license']}, "
                f"registry says {entry['license']}"
            )
    for asset, row in by_asset.items():
        if row["license"] in UNKNOWN_LICENSES:
            errors.append(f"{asset}: license is {row['license'] or '(empty)'} — audit incomplete")
        if any(c in row["license"] for c in COPYLEFT) and row["ships"].lower() == "yes":
            errors.append(f"{asset}: copyleft license {row['license']} must not ship")
        if row["ships"].lower() == "yes" and asset not in registered:
            errors.append(f"{asset}: marked Ships? = Yes but has no registry entry")
    return errors


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    text = (root / "docs" / "models.md").read_text(encoding="utf-8")
    manifest = json.loads((root / "models" / "registry.json").read_text(encoding="utf-8"))
    errors = check(text, manifest)
    if errors:
        for error in errors:
            print(f"FAIL: {error}")
        return 1
    print("license audit OK: every registered model is audited, nothing copyleft ships")
    return 0


if __name__ == "__main__":
    sys.exit(main())
