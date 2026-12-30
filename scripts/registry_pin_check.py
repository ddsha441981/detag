#!/usr/bin/env python3
"""Registry pinning cross-check (P2-099, E2.10).

Cross-checks the human-authored pinning table `models/models.toml`
against the machine-read manifest `models/registry.json` (the file
boot verifies against):

  1. The two tables pin the same set of model ids — nothing in one
     without the other (a model added to one and forgotten in the
     other is drift, not a partial pin).
  2. Per model: sha256, license and source agree exactly (the TOML
     `source` must equal the registry `source_url`). The sha is the
     real pin; a mismatch means do not ship and do not silently
     re-pin (P2-098 policy — re-pin only through governance, ADR +
     table + registry together).
  3. Every TOML entry carries a non-empty version (the upstream
     release identifier the pin corresponds to) and exactly the
     five known fields (`id`, `version`, `sha256`, `license`,
     `source`) — an unknown field is a typo worth failing on, and a
     missing version would let a re-pin drop its provenance.

On-disk verification is NOT this script's job: `ensure_models`
(boot) and `scripts/export_onnx.py verify` sha-check the files
against the registry. Stdlib only; exit 0 when every check passes,
exit 1 listing each failure.

Usage: `python3 scripts/registry_pin_check.py` (run from anywhere;
paths resolve against the repo root, the parent of `scripts/`).
"""

from __future__ import annotations

import json
import sys
import tomllib
from pathlib import Path

KNOWN_FIELDS = ("id", "version", "sha256", "license", "source")


def parse_table(text: str) -> tuple[list[dict[str, str]], list[str]]:
    """Parse pinning entries out of a models.toml document.

    Returns (entries, errors): entries are dicts keyed by field
    name; errors covers a TOML parse failure, a missing/empty
    `[[model]]` table, a duplicate id, an unknown field, or an
    empty field value.
    """
    try:
        data = tomllib.loads(text)
    except tomllib.TOMLDecodeError as err:
        return [], [f"models.toml does not parse: {err}"]
    entries = data.get("model")
    if not isinstance(entries, list) or not entries:
        return [], ["models.toml has no [[model]] entries"]
    errors: list[str] = []
    seen: set[str] = set()
    for entry in entries:
        if not isinstance(entry, dict):
            errors.append("models.toml [[model]] entry is not a table")
            continue
        for key in entry:
            if key not in KNOWN_FIELDS:
                errors.append(f"{entry.get('id', '?')}: unknown field {key!r} in models.toml")
        model_id = entry.get("id", "")
        if not isinstance(model_id, str) or not model_id.strip():
            errors.append("models.toml [[model]] entry has no id")
            continue
        if model_id in seen:
            errors.append(f"{model_id}: duplicate id in models.toml")
            continue
        seen.add(model_id)
        for field in KNOWN_FIELDS:
            value = entry.get(field)
            if not isinstance(value, str) or not value.strip():
                errors.append(f"{model_id}: field {field!r} is missing or empty in models.toml")
    return entries, errors


def check(toml_text: str, manifest: dict) -> list[str]:
    """Cross-check a pinning table against a registry manifest.

    Returns the list of failures (empty = pass). Pure function over
    the two documents, so unit tests need no repo files.
    """
    entries, errors = parse_table(toml_text)
    if errors:
        return errors
    by_id = {e["id"]: e for e in entries}
    registered = {m["model_id"]: m for m in manifest.get("models", [])}

    for model_id, pin in by_id.items():
        entry = registered.get(model_id)
        if entry is None:
            errors.append(f"{model_id}: pinned in models.toml but not in registry.json")
            continue
        if pin["sha256"] != entry.get("sha256"):
            errors.append(
                f"{model_id}: sha256 drift — models.toml says {pin['sha256']}, "
                f"registry.json says {entry.get('sha256')}"
            )
        if pin["license"] != entry.get("license"):
            errors.append(
                f"{model_id}: license drift — models.toml says {pin['license']}, "
                f"registry.json says {entry.get('license')}"
            )
        if pin["source"] != entry.get("source_url"):
            errors.append(
                f"{model_id}: source drift — models.toml says {pin['source']}, "
                f"registry.json says {entry.get('source_url')}"
            )
    for model_id in registered:
        if model_id not in by_id:
            errors.append(f"{model_id}: registered in registry.json but not in models.toml")
    return errors


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    toml_text = (root / "models" / "models.toml").read_text(encoding="utf-8")
    manifest = json.loads((root / "models" / "registry.json").read_text(encoding="utf-8"))
    errors = check(toml_text, manifest)
    if errors:
        for error in errors:
            print(f"FAIL: {error}")
        return 1
    print("registry pins OK: models.toml and registry.json agree on every model")
    return 0


if __name__ == "__main__":
    sys.exit(main())
