"""Tests for scripts/license_audit_check.py (P2-097).

The checker cross-reads the license-audit table in docs/models.md
against models/registry.json: every registered model must have a
SHIPPED table row with the same license, every SHIPPED row must have
a registry entry, no copyleft license may ship, and no row may carry
an unknown license. Fixtures are synthetic in-memory documents —
no repo files are read here.
"""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import license_audit_check


def doc(rows: list[str]) -> str:
    body = "\n".join(rows)
    return (
        "# Model cards\n\n"
        "<!-- LICENSE-AUDIT-START -->\n"
        "| Asset | License | Redistribute? | Attribution? | Ships? | Note |\n"
        "| --- | --- | --- | --- | --- | --- |\n"
        f"{body}\n"
        "<!-- LICENSE-AUDIT-END -->\n"
    )


def registry(entries: list[dict[str, str]]) -> dict:
    return {
        "registry_version": 1,
        "models": [
            {
                "model_id": e["model_id"],
                "file": e.get("file", "m.onnx"),
                "sha256": "0" * 64,
                "license": e["license"],
                "source_url": "https://example.invalid/m.onnx",
            }
            for e in entries
        ],
    }


GOOD_ROWS = [
    "| big-lama | Apache-2.0 | Yes | Yes — Apache notice | Yes | Shipped inpainter |",
    "| pp-ocrv5-mobile-det | Apache-2.0 | Yes | Yes — Apache notice | Yes | Shipped detector |",
    "| east-text-detection | GPL-3.0 | No — copyleft | Yes — if ever used | No | No model pinned |",
]


class TestLicenseAuditCheck(unittest.TestCase):
    def test_happy_path_passes(self) -> None:
        errors = license_audit_check.check(
            doc(GOOD_ROWS),
            registry(
                [
                    {"model_id": "big-lama", "license": "Apache-2.0"},
                    {"model_id": "pp-ocrv5-mobile-det", "license": "Apache-2.0"},
                ]
            ),
        )
        self.assertEqual(errors, [])

    def test_registered_model_missing_from_table_fails(self) -> None:
        errors = license_audit_check.check(
            doc(GOOD_ROWS[:1]),
            registry(
                [
                    {"model_id": "big-lama", "license": "Apache-2.0"},
                    {"model_id": "pp-ocrv5-mobile-det", "license": "Apache-2.0"},
                ]
            ),
        )
        self.assertTrue(any("pp-ocrv5-mobile-det" in e and "no audit row" in e for e in errors))

    def test_license_mismatch_between_table_and_registry_fails(self) -> None:
        rows = [GOOD_ROWS[0].replace("Apache-2.0", "MIT")] + GOOD_ROWS[1:]
        errors = license_audit_check.check(
            doc(rows),
            registry(
                [
                    {"model_id": "big-lama", "license": "Apache-2.0"},
                    {"model_id": "pp-ocrv5-mobile-det", "license": "Apache-2.0"},
                ]
            ),
        )
        self.assertTrue(any("big-lama" in e and "license mismatch" in e for e in errors))

    def test_shipped_row_without_registry_entry_fails(self) -> None:
        rows = GOOD_ROWS + [
            "| mystery-model | Apache-2.0 | Yes | Yes | Yes | Ships but unregistered |",
        ]
        errors = license_audit_check.check(
            doc(rows),
            registry(
                [
                    {"model_id": "big-lama", "license": "Apache-2.0"},
                    {"model_id": "pp-ocrv5-mobile-det", "license": "Apache-2.0"},
                ]
            ),
        )
        self.assertTrue(any("mystery-model" in e and "no registry entry" in e for e in errors))

    def test_copyleft_shipped_fails(self) -> None:
        rows = [
            "| east-text-detection | GPL-3.0 | No — copyleft | Yes | Yes | Would ship GPL |",
        ]
        errors = license_audit_check.check(doc(rows), registry([]))
        self.assertTrue(any("GPL-3.0" in e and "must not ship" in e for e in errors))

    def test_unknown_license_fails(self) -> None:
        rows = [
            "| new-model | UNKNOWN | Unknown | Unknown | No | Not audited yet |",
        ]
        errors = license_audit_check.check(doc(rows), registry([]))
        self.assertTrue(any("UNKNOWN" in e for e in errors))

    def test_missing_table_markers_fails(self) -> None:
        errors = license_audit_check.check("# Model cards\n\n(no table here)\n", registry([]))
        self.assertTrue(any("markers" in e for e in errors))

    def test_empty_table_fails(self) -> None:
        errors = license_audit_check.check(doc([]), registry([]))
        self.assertTrue(any("no audit rows" in e for e in errors))


if __name__ == "__main__":
    unittest.main()
