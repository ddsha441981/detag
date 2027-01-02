"""Tests for scripts/registry_pin_check.py (P2-099).

The checker cross-reads the pinning table in models/models.toml
against models/registry.json: the two tables must pin the same set
of model ids, and per model the sha256, license and source must
agree exactly, with a non-empty version recorded. Fixtures are
synthetic in-memory documents — no repo files are read here —
except the real-files test, which proves the committed table
matches the committed registry.
"""

from __future__ import annotations

import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import registry_pin_check

ROOT = Path(__file__).resolve().parent.parent


def toml(entries: list[dict[str, str]]) -> str:
    out = []
    for e in entries:
        out.append("[[model]]")
        for key in ("id", "version", "sha256", "license", "source"):
            out.append(f'{key} = "{e[key]}"')
    return "\n".join(out) + "\n"


def registry(entries: list[dict[str, str]]) -> dict:
    return {
        "registry_version": 1,
        "models": [
            {
                "model_id": e["id"],
                "file": e.get("file", "m.onnx"),
                "sha256": e["sha256"],
                "license": e["license"],
                "source_url": e["source"],
            }
            for e in entries
        ],
    }


GOOD = [
    {
        "id": "big-lama",
        "version": "c3c0c9e468934d62e79c329e35d82dd09ff8c444",
        "sha256": "1" * 64,
        "license": "Apache-2.0",
        "source": "https://example.invalid/lama_fp32.onnx",
    },
    {
        "id": "pp-ocrv5-mobile-det",
        "version": "paddle3.0.0",
        "sha256": "2" * 64,
        "license": "Apache-2.0",
        "source": "https://example.invalid/PP-OCRv5_mobile_det_infer.onnx",
    },
]


class TestRegistryPinCheck(unittest.TestCase):
    def test_happy_path_passes(self) -> None:
        self.assertEqual(registry_pin_check.check(toml(GOOD), registry(GOOD)), [])

    def test_committed_table_matches_committed_registry(self) -> None:
        """The real files agree — the drift the checker guards against
        has not happened to the committed pins."""
        text = (ROOT / "models" / "models.toml").read_text(encoding="utf-8")
        manifest = json.loads((ROOT / "models" / "registry.json").read_text(encoding="utf-8"))
        self.assertEqual(registry_pin_check.check(text, manifest), [])

    def test_sha_drift_fails(self) -> None:
        """A re-exported or tampered model whose sha changed in one
        table only is drift: the checker refuses, and the sha gate is
        what boot enforces (ShaMismatch refuses start)."""
        drifted = [dict(GOOD[0], sha256="3" * 64), GOOD[1]]
        errors = registry_pin_check.check(toml(drifted), registry(GOOD))
        self.assertTrue(any("big-lama" in e and "sha256 drift" in e for e in errors))

    def test_license_drift_fails(self) -> None:
        drifted = [dict(GOOD[0], license="MIT"), GOOD[1]]
        errors = registry_pin_check.check(toml(drifted), registry(GOOD))
        self.assertTrue(any("big-lama" in e and "license drift" in e for e in errors))

    def test_source_drift_fails(self) -> None:
        drifted = [dict(GOOD[0], source="https://example.invalid/other.onnx"), GOOD[1]]
        errors = registry_pin_check.check(toml(drifted), registry(GOOD))
        self.assertTrue(any("big-lama" in e and "source drift" in e for e in errors))

    def test_model_pinned_but_not_registered_fails(self) -> None:
        errors = registry_pin_check.check(toml(GOOD), registry(GOOD[:1]))
        self.assertTrue(
            any("pp-ocrv5-mobile-det" in e and "not in registry.json" in e for e in errors)
        )

    def test_model_registered_but_not_pinned_fails(self) -> None:
        errors = registry_pin_check.check(toml(GOOD[:1]), registry(GOOD))
        self.assertTrue(
            any("pp-ocrv5-mobile-det" in e and "not in models.toml" in e for e in errors)
        )

    def test_missing_version_fails(self) -> None:
        entry = {k: v for k, v in GOOD[0].items() if k != "version"}
        text = "[[model]]\n" + "".join(f'{k} = "{v}"\n' for k, v in entry.items())
        text += toml(GOOD[1:])
        errors = registry_pin_check.check(text, registry(GOOD))
        self.assertTrue(any("big-lama" in e and "version" in e for e in errors))

    def test_empty_version_fails(self) -> None:
        drifted = [dict(GOOD[0], version=""), GOOD[1]]
        errors = registry_pin_check.check(toml(drifted), registry(GOOD))
        self.assertTrue(any("big-lama" in e and "version" in e for e in errors))

    def test_unknown_field_fails(self) -> None:
        text = toml(GOOD).replace(
            'id = "big-lama"', 'id = "big-lama"\nnote = "a stray field"', 1
        )
        errors = registry_pin_check.check(text, registry(GOOD))
        self.assertTrue(any("big-lama" in e and "unknown field" in e for e in errors))

    def test_duplicate_id_fails(self) -> None:
        errors = registry_pin_check.check(toml(GOOD + [GOOD[0]]), registry(GOOD))
        self.assertTrue(any("big-lama" in e and "duplicate id" in e for e in errors))

    def test_unparseable_toml_fails(self) -> None:
        errors = registry_pin_check.check("[[model]\nthis is not toml\n", registry(GOOD))
        self.assertTrue(any("does not parse" in e for e in errors))

    def test_empty_table_fails(self) -> None:
        errors = registry_pin_check.check("# no models here\n", registry(GOOD))
        self.assertTrue(any("no [[model]] entries" in e for e in errors))


if __name__ == "__main__":
    unittest.main()
