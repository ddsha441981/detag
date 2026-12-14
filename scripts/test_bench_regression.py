"""Tests for scripts/bench_regression.py (P2-067).

The gate compares fresh criterion `main` estimates against the
committed baselines and fails on >10% mean regression. Fixtures
are synthetic criterion/baseline trees in a temp dir.
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "bench_regression.py"


def write_fresh(root: Path, binary: str, bench_id: str, mean_ns: float) -> None:
    path = root / binary / bench_id / "main" / "estimates.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(
            {
                "mean": {"point_estimate": mean_ns},
                "median": {"point_estimate": mean_ns},
            }
        ),
        encoding="utf-8",
    )


def write_committed(root: Path, binary: str, estimates: dict[str, float]) -> None:
    root.mkdir(parents=True, exist_ok=True)
    doc = {
        "bench": binary,
        "baseline": "main",
        "unit": "ns",
        "estimates": {
            bench_id: {"mean_ns": mean_ns, "median_ns": mean_ns}
            for bench_id, mean_ns in estimates.items()
        },
    }
    (root / f"{binary}.json").write_text(json.dumps(doc), encoding="utf-8")


class BenchRegressionTest(unittest.TestCase):
    def run_gate(
        self,
        fresh: dict[tuple[str, str], float],
        committed: dict[str, dict[str, float]],
        extra: list[str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        criterion = Path(tmp.name) / "criterion"
        baselines = Path(tmp.name) / "baselines"
        for (binary, bench_id), mean_ns in fresh.items():
            write_fresh(criterion, binary, bench_id, mean_ns)
        for binary, estimates in committed.items():
            write_committed(baselines, binary, estimates)
        return subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--criterion-dir",
                str(criterion),
                "--baselines-dir",
                str(baselines),
                *(extra or []),
            ],
            capture_output=True,
            text=True,
        )

    def test_within_threshold_passes(self) -> None:
        result = self.run_gate(
            {("encode", "jpeg_512"): 105.0},
            {"encode": {"jpeg_512": 100.0}},
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("OK", result.stdout)

    def test_regression_over_10_percent_fails(self) -> None:
        result = self.run_gate(
            {("encode", "jpeg_512"): 111.0},
            {"encode": {"jpeg_512": 100.0}},
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("REGRESSION", result.stderr)
        self.assertIn("encode/jpeg_512", result.stderr)

    def test_exactly_10_percent_passes(self) -> None:
        result = self.run_gate(
            {("encode", "png_4k"): 110.0},
            {"encode": {"png_4k": 100.0}},
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_improvement_passes(self) -> None:
        result = self.run_gate(
            {("encode", "webp_1080p"): 50.0},
            {"encode": {"webp_1080p": 100.0}},
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_new_leg_without_baseline_is_info_not_failure(self) -> None:
        result = self.run_gate(
            {("encode", "jpeg_512"): 100.0, ("encode", "webp_512"): 999.0},
            {"encode": {"jpeg_512": 100.0}},
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("new leg", result.stdout)

    def test_no_comparable_bench_fails(self) -> None:
        result = self.run_gate({}, {"encode": {"jpeg_512": 100.0}})
        self.assertEqual(result.returncode, 1)
        self.assertIn("no bench", result.stderr)

    def test_custom_threshold(self) -> None:
        result = self.run_gate(
            {("encode", "jpeg_512"): 120.0},
            {"encode": {"jpeg_512": 100.0}},
            extra=["--threshold", "0.25"],
        )
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
