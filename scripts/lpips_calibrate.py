#!/usr/bin/env python3
"""P2-079 LPIPS calibration: measure LPIPS-VGG on the metric-validation
suite's degraded pairs and decide whether an LPIPS floor separates
good from bad (ADR-0141).

The validation suite (crates/engine/tests/metric_validation.rs) proves
the SSIM/PSNR gate bites on global degradations at full resolution
(512x512, engine metrics). This script measures the SAME named
degradations with the P2-074 spike harness (scripts/lpips_spike.py:
VGG16-features ONNX + lpips-nnx lin weights, official v0.1 formula)
at 256x256, and adds the spike's fill pairs (flat / checker /
tone-shift, LPIPS 0.0303 / 0.0425 / 0.0042) plus its LaMa reference
(0.0044, NOT re-run here — committed in docs/eval/lpips-spike-p2-074.md)
so the separation question is answered on one table.

Recipe note: the degradations here are PIL (GaussianBlur radius =
sigma; resize LANCZOS round-trip), while the Rust suite uses
image::imageops (blur sigma; Triangle round-trip). The pixels differ
slightly between harnesses — calibration is about separation margins
(orders of magnitude: 0.004 vs 0.03 vs 0.14), not 4th-decimal
equality. The numpy SSIM/PSNR columns below (256, same pixels as
the LPIPS leg) cross-check the verdict direction against the
engine's full-res pins; both must FAIL the gate on every degraded
pair.

LPIPS is reported, never gated (ADR-0136): even a clean floor
candidate stays informational in `ReportMetrics.lpips_unmasked`
until a wiring ticket decides enforcement.

Usage:
  .scratch/p2-056/venv/bin/python scripts/lpips_calibrate.py [--out PATH]
Needs: onnxruntime, numpy, pillow (scratch venv, not a repo dep).
The built VGG model + lin weights stay in .scratch/p2-074; no .pth
is ever loaded (pickle).
"""
from __future__ import annotations

import argparse
import io
import json
import sys
import time
from pathlib import Path

import numpy as np
from PIL import Image, ImageFilter

REPO = Path(__file__).resolve().parent.parent
SCRATCH = REPO / ".scratch" / "p2-074"
OUT_SCRATCH = REPO / ".scratch" / "p2-079"
FIXTURE = REPO / "fixtures" / "images" / "img-512-png-clean.png"

sys.path.insert(0, str(REPO / "scripts"))
import lpips_spike as spike  # noqa: E402  (reuses Lpips, SSIM/PSNR, lin weights)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", type=Path,
                    default=REPO / "docs" / "eval" / "lpips-calibration-p2-079.md")
    args = ap.parse_args()

    clean512 = np.asarray(Image.open(FIXTURE).convert("RGB"))
    clean = np.asarray(Image.fromarray(clean512).resize((256, 256), Image.LANCZOS))
    y0, x0, y1, x1 = 110, 100, 140, 160  # P2-045 probe box scaled to 256
    mask = np.zeros((256, 256), dtype=np.uint8)
    mask[y0:y1, x0:x1] = 255
    marked = clean.copy()
    marked[y0:y1, x0:x1] = (20, 20, 20)

    def resize_rt(img: np.ndarray, scale: float) -> np.ndarray:
        h, w = img.shape[:2]
        small = Image.fromarray(img).resize(
            (round(w * scale), round(h * scale)), Image.LANCZOS)
        return np.asarray(small.resize((w, h), Image.LANCZOS))

    pairs: dict[str, np.ndarray] = {}
    pairs["identical"] = clean
    pairs["blur-sigma-1"] = np.asarray(
        Image.fromarray(clean).filter(ImageFilter.GaussianBlur(1)))
    pairs["blur-sigma-2"] = np.asarray(
        Image.fromarray(clean).filter(ImageFilter.GaussianBlur(2)))
    pairs["resize-50pct"] = resize_rt(clean, 0.5)
    pairs["resize-25pct"] = resize_rt(clean, 0.25)
    # Fill pairs (same build as the P2-074 spike, for the separation
    # question: the gate passes every fill by construction, LPIPS
    # must separate the bad ones from LaMa-quality).
    flat = marked.copy()
    ring = clean[max(0, y0 - 8):y0, x0:x1].reshape(-1, 3).mean(axis=0)
    flat[y0:y1, x0:x1] = ring.astype(np.uint8)
    pairs["flat-fill"] = flat
    tone = marked.copy()
    tone[y0:y1, x0:x1] = np.clip(
        clean[y0:y1, x0:x1].astype(np.float64) + 25, 0, 255).astype(np.uint8)
    pairs["tone-shift-fill"] = tone
    checker = marked.copy()
    yy, xx = np.mgrid[y0:y1, x0:x1]
    checker[y0:y1, x0:x1] = np.where(
        ((xx // 4 + yy // 4) % 2)[..., None] == 0, 200, 40).astype(np.uint8)
    pairs["checker-fill"] = checker

    lp = spike.Lpips(spike.VGG_MODEL, spike.load_lin_weights(spike.LIN_NPZ))
    rows = []
    t_lp = 0.0
    for name, img in pairs.items():
        a = (clean.transpose(2, 0, 1)[None] / 255.0).astype(np.float64)
        b = (img.transpose(2, 0, 1)[None] / 255.0).astype(np.float64)
        t1 = time.monotonic()
        d = lp.distance(a, b)
        t_lp += time.monotonic() - t1
        s_full = spike.ssim_full(clean, img)
        s_comp = spike.ssim_complement(clean, img, mask)
        p_full = spike.psnr(clean, img)
        p_comp = spike.psnr_complement(clean, img, mask)
        gate = "PASS" if (s_comp >= 0.98 and p_comp >= 38.0) else "FAIL"
        rows.append({"pair": name, "ssim_full_256": round(s_full, 4),
                     "ssim_comp_256": round(s_comp, 4),
                     "psnr_full_256": round(p_full, 2) if p_full != float("inf") else "inf",
                     "psnr_comp_256": round(p_comp, 2) if p_comp != float("inf") else "inf",
                     "lpips": round(d, 4), "gate_256": gate})
        print(f"{name:16s} ssim_c={s_comp:.4f} psnr_c={p_comp if p_comp != float('inf') else 'inf'} "
              f"lpips={d:.4f} gate={gate}")

    report = {
        "fixture": "fixtures/images/img-512-png-clean.png resized 256x256 (LANCZOS)",
        "mask_box_256": [y0, x0, y1, x1],
        "lpips_model": "VGG16 features from timm/vgg16.tv_in1k safetensors "
                       "(sha256 57b026918159a6bf9faf8405c3a551903768e7138989d9c6224a14227203fad8), "
                       "lin weights lpips-nnx 0.1.0 lpips_lins.npz (1472 params)",
        "lpips_wall_s_per_pair_mean": round(t_lp / len(rows), 2),
        "engine_pins_512": "crates/engine/tests/fixtures/metric-validation-vectors.json "
                           "(same named degradations, image::imageops, full 512 res)",
        "lama_reference_lpips": 0.0044,
        "rows": rows,
    }
    OUT_SCRATCH.mkdir(parents=True, exist_ok=True)
    (OUT_SCRATCH / "lpips-calibration-results.json").write_text(
        json.dumps(report, indent=2) + "\n")

    lines = ["# LPIPS calibration (P2-079)",
             "",
             "> Generated by `scripts/lpips_calibrate.py` (ADR-0141) on 2026-12-17. "
             "LPIPS-VGG (official v0.1 formula; VGG16 trunk from timm/vgg16.tv_in1k "
             "safetensors, sha256 57b02691...fad8; lin weights from lpips-nnx 0.1.0 "
             "`lpips_lins.npz`, 1472 params, BSD-2-Clause). Fixture: "
             "`fixtures/images/img-512-png-clean.png` resized to 256x256 (LANCZOS); "
             "mask box y 110..140, x 100..160 (P2-045 probe box scaled). SSIM/PSNR "
             "here are the numpy P2-071 convention at 256 on the same pixels as the "
             "LPIPS leg; the engine's full-res (512) pins live in "
             "`crates/engine/tests/fixtures/metric-validation-vectors.json` — the two "
             "harnesses use different blur/resize implementations (PIL vs "
             "image::imageops), so the numbers differ in the 3rd decimal, but the "
             "verdict direction must agree. Gate = SSIM-comp >= 0.98 AND PSNR-comp "
             ">= 38 dB (quality policy §2). LPIPS has no gate role — it is reported, "
             "never gated (ADR-0136). Lower LPIPS = more similar.",
             "",
             "| pair | SSIM comp (256) | PSNR comp (256) | LPIPS | gate (256) |",
             "| --- | --- | --- | --- | --- |"]
    for r in rows:
        lines.append(f"| {r['pair']} | {r['ssim_comp_256']} | {r['psnr_comp_256']} | "
                     f"{r['lpips']} | {r['gate_256']} |")
    lines += ["",
              "LaMa reference (P2-074 spike, NOT re-run here): LPIPS 0.0044, gate PASS.",
              "",
              "## Verdict",
              "",
              "See ADR-0141 §3 — the floor decision and its margins live there, not "
              "in this table.",
              ""]
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text("\n".join(lines))
    print("wrote", args.out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
