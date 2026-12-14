#!/usr/bin/env python3
"""Regression gate: fresh criterion estimates vs committed baselines.

P2-067. The benchmarks doc's rule — "Regression > 10% on any
benchmark without an ADR = fix ticket next run" — was manual:
`just bench` overwrites the committed baselines via
bench_baseline.py, so a regression was recorded, not caught.
This gate compares the fresh `main`-baseline estimates under
target/criterion/ against the COMMITTED
crates/engine/benches/baselines/*.json BEFORE they are
overwritten, and fails when any bench present in both regressed
by more than the threshold (mean, default 10%).

Usage: python3 scripts/bench_regression.py [--threshold 0.10]
       [--criterion-dir DIR] [--baselines-dir DIR]
Run after `cargo bench ... -- --save-baseline main`, before
`python3 scripts/bench_baseline.py` copies the new numbers over
the committed ones. Benches with no committed row (new legs) or
no fresh estimate (model-gated legs skipped) are reported, not
failed. Exit 0 = no regression, 1 = regression or no data.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

BENCHES = ("detect", "inpaint", "encode", "full_job", "decode")
DEFAULT_THRESHOLD = 0.10


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def collect_fresh(criterion_dir: Path) -> dict[str, dict[str, float]]:
    """{bench binary: {bench id: mean_ns}} from main baselines."""
    found: dict[str, dict[str, float]] = {name: {} for name in BENCHES}
    if not criterion_dir.is_dir():
        return found
    for estimates in sorted(criterion_dir.rglob("estimates.json")):
        parts = estimates.relative_to(criterion_dir).parts
        if len(parts) < 3 or parts[-2] != "main":
            continue
        binary = parts[0]
        if binary not in found:
            continue
        bench_id = "/".join(parts[1:-2])
        data = json.loads(estimates.read_text(encoding="utf-8"))
        found[binary][bench_id] = data["mean"]["point_estimate"]
    return found


def load_committed(baselines_dir: Path) -> dict[str, dict[str, float]]:
    """{bench binary: {bench id: mean_ns}} from committed JSON."""
    committed: dict[str, dict[str, float]] = {}
    for name in BENCHES:
        path = baselines_dir / f"{name}.json"
        if not path.is_file():
            committed[name] = {}
            continue
        doc = json.loads(path.read_text(encoding="utf-8"))
        committed[name] = {
            bench_id: est["mean_ns"]
            for bench_id, est in doc.get("estimates", {}).items()
        }
    return committed


def regressions(
    fresh: dict[str, dict[str, float]],
    committed: dict[str, dict[str, float]],
    threshold: float,
) -> tuple[list[str], list[str], int]:
    """(regression lines, info lines, compared count)."""
    bad: list[str] = []
    info: list[str] = []
    compared = 0
    for name in BENCHES:
        for bench_id, mean_ns in sorted(fresh.get(name, {}).items()):
            old = committed.get(name, {}).get(bench_id)
            if old is None:
                info.append(f"{name}/{bench_id}: new leg, no committed baseline")
                continue
            compared += 1
            delta = (mean_ns - old) / old if old > 0 else 0.0
            line = (
                f"{name}/{bench_id}: {old / 1e6:.2f}ms -> "
                f"{mean_ns / 1e6:.2f}ms ({delta:+.1%})"
            )
            if delta > threshold:
                bad.append(line)
            else:
                info.append(line)
        for bench_id in sorted(committed.get(name, {})):
            if bench_id not in fresh.get(name, {}):
                info.append(
                    f"{name}/{bench_id}: no fresh estimate (leg skipped?)"
                )
    return bad, info, compared


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--threshold", type=float, default=DEFAULT_THRESHOLD)
    parser.add_argument("--criterion-dir", type=Path, default=None)
    parser.add_argument("--baselines-dir", type=Path, default=None)
    args = parser.parse_args(argv)
    root = repo_root()
    criterion_dir = args.criterion_dir or (root / "target" / "criterion")
    baselines_dir = (
        args.baselines_dir or (root / "crates" / "engine" / "benches" / "baselines")
    )
    fresh = collect_fresh(criterion_dir)
    committed = load_committed(baselines_dir)
    bad, info, compared = regressions(fresh, committed, args.threshold)
    for line in info:
        print(f"bench-regression: {line}")
    if compared == 0:
        print(
            "bench-regression: FAIL — no bench had both a fresh "
            "estimate and a committed baseline (run cargo bench first)",
            file=sys.stderr,
        )
        return 1
    if bad:
        for line in bad:
            print(f"bench-regression: REGRESSION {line}", file=sys.stderr)
        print(
            f"bench-regression: FAIL — {len(bad)} bench(es) regressed "
            f">{args.threshold:.0%} without an ADR (benchmarks doc rule)",
            file=sys.stderr,
        )
        return 1
    print(
        f"bench-regression: OK — {compared} bench(es) within "
        f"+{args.threshold:.0%} of committed baselines"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
