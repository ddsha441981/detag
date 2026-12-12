#!/usr/bin/env python3
"""P2-056 INT8 quantized spike: FP32 vs INT8 LaMa, speed vs SSIM delta.

Spike only (ADR-0118): quantizes the pinned lama_fp32.onnx with ONNX
Runtime dynamic quantization into a scratch dir, runs FP32 and INT8 on
the 512 clean fixture + a synthetic mark, and reports wall time,
masked/full PSNR and windowed SSIM of the composite vs the clean
original, plus the INT8-vs-FP32 output delta. Nothing here ships: the
quantized artifact stays in scratch, the registry pin is untouched,
and no output below the quality floor (SSIM >= 0.98 unmasked,
docs/02-REQUIREMENTS/04-quality-policy.md) may ever be served.

Usage:
  int8_spike.py --model .scratch/p2-045/lama_fp32.onnx \
      --fixture fixtures/images/img-512-png-clean.png \
      --out-dir .scratch/p2-056
Needs: onnxruntime, onnx, numpy, pillow (scratch venv, not a repo dep).
"""
from __future__ import annotations

import argparse
import json
import time
from pathlib import Path

import numpy as np
import onnxruntime as ort
from onnxruntime.quantization import QuantType, quantize_dynamic
from PIL import Image

MASK_BOX = (220, 200, 280, 320)  # y0, x0, y1, x1 — the P2-045 probe box


def psnr(a: np.ndarray, b: np.ndarray) -> float:
    mse = float(np.mean((a.astype(np.float64) - b.astype(np.float64)) ** 2))
    return float("inf") if mse == 0 else 10.0 * np.log10(255.0**2 / mse)


def _box_mean(x: np.ndarray, w: int = 11) -> np.ndarray:
    """11x11 box mean via integral image, edge-clamped by padding."""
    pad = w // 2
    xp = np.pad(x, pad, mode="edge")
    ii = np.pad(xp, ((1, 0), (1, 0))).cumsum(0).cumsum(1)
    s = ii[w:, w:] - ii[:-w, w:] - ii[w:, :-w] + ii[:-w, :-w]
    return s / float(w * w)


def ssim_luma(a: np.ndarray, b: np.ndarray) -> float:
    """Windowed SSIM on luminance (Wang et al., 11x11 box window)."""
    ya = a.astype(np.float64) @ np.array([0.299, 0.587, 0.114])
    yb = b.astype(np.float64) @ np.array([0.299, 0.587, 0.114])
    c1, c2 = 6.5025, 58.5225  # (0.01*255)^2, (0.03*255)^2 — metrics.rs
    mua, mub = _box_mean(ya), _box_mean(yb)
    va = _box_mean(ya * ya) - mua**2
    vb = _box_mean(yb * yb) - mub**2
    cov = _box_mean(ya * yb) - mua * mub
    num = (2 * mua * mub + c1) * (2 * cov + c2)
    den = (mua**2 + mub**2 + c1) * (va + vb + c2)
    return float(np.mean(num / den))


def run_model(path: Path, img: np.ndarray, mask: np.ndarray, reps: int = 3):
    sess = ort.InferenceSession(str(path), providers=["CPUExecutionProvider"])
    feed = {"image": img, "mask": mask}
    out = sess.run(None, feed)[0]  # warm-up, untimed
    times = []
    for _ in range(reps):
        t0 = time.monotonic()
        out = sess.run(None, feed)[0]
        times.append(time.monotonic() - t0)
    return out, sorted(times)[len(times) // 2]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", required=True)
    ap.add_argument("--fixture", required=True)
    ap.add_argument("--out-dir", required=True)
    args = ap.parse_args()
    model, out_dir = Path(args.model), Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    clean = np.asarray(Image.open(args.fixture).convert("RGB"))
    assert clean.shape == (512, 512, 3), clean.shape
    y0, x0, y1, x1 = MASK_BOX
    marked = clean.copy()
    marked[y0:y1, x0:x1] = (20, 20, 20)  # synthetic dark mark
    mask = np.zeros((1, 1, 512, 512), dtype=np.float32)
    mask[:, :, y0:y1, x0:x1] = 1.0
    img = (marked.transpose(2, 0, 1)[None] / 255.0).astype(np.float32)

    variants = {"fp32": model}
    for name, qtype in (("int8-quint8", QuantType.QUInt8),
                        ("int8-qint8", QuantType.QInt8)):
        dst = out_dir / f"lama_{name}.onnx"
        quantize_dynamic(str(model), str(dst), weight_type=qtype)
        variants[name] = dst

    results = {}
    composites = {}
    for name, path in variants.items():
        out, wall = run_model(path, img, mask)
        raw = out[0].transpose(1, 2, 0)
        if raw.max() > 1.5:  # LaMa emits 0..255 (P2-045 probe contract)
            raw = raw / 255.0
        pred = np.clip(raw, 0, 1)
        comp = marked.copy()
        comp[y0:y1, x0:x1] = (pred[y0:y1, x0:x1] * 255).round().astype(np.uint8)
        composites[name] = comp
        unmasked = np.ones((512, 512), bool)
        unmasked[y0:y1, x0:x1] = False
        results[name] = {
            "size_mb": round(path.stat().st_size / 1e6, 1),
            "wall_s_median3": round(wall, 3),
            "psnr_full_vs_clean": round(psnr(comp, clean), 2),
            "psnr_masked_vs_clean": round(
                psnr(comp[y0:y1, x0:x1], clean[y0:y1, x0:x1]), 2),
            "ssim_full_vs_clean": round(ssim_luma(comp, clean), 4),
            "unmasked_bit_exact": bool(
                np.array_equal(comp[unmasked], marked[unmasked])),
        }
    for name in variants:
        if name != "fp32":
            results[name]["psnr_vs_fp32_composite"] = round(
                psnr(composites[name], composites["fp32"]), 2)
            results[name]["ssim_vs_fp32_composite"] = round(
                ssim_luma(composites[name], composites["fp32"]), 4)
            results[name]["speedup_vs_fp32"] = round(
                results["fp32"]["wall_s_median3"]
                / results[name]["wall_s_median3"], 2)

    print(json.dumps(results, indent=2))
    (out_dir / "int8-spike-results.json").write_text(
        json.dumps(results, indent=2) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
