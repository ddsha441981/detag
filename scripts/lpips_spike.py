#!/usr/bin/env python3
"""P2-074 LPIPS optional spike: ONNX LPIPS (VGG) vs SSIM disagreements.

Spike only (ADR-0136): builds a VGG16-features ONNX model from the
timm/vgg16.tv_in1k safetensors (torchvision ImageNet weights — the exact
trunk the official LPIPS-vgg uses), loads the LPIPS linear weights from
the lpips-nnx PyPI wheel's bundled ``lpips_lins.npz`` (BSD-2-Clause,
Zhang et al.; 1472 params, keys lin0..lin4), and measures LPIPS-VGG
against the engine's gaussian SSIM / complement PSNR on degraded and
inpainted pairs. Nothing here ships: the built model and the weights
stay in scratch, the registry pin is untouched, no PF_ var is added
(the flag is DESIGNED in the ADR, not implemented), and no production
code changes.

Why VGG, not AlexNet: the official LPIPS default is AlexNet, but the
only linear weights available in a safe (non-pickle) format are the
VGG ones bundled by lpips-nnx. The official alex.pth/vgg.pth are
legacy torch.save pickles — pickle executes code on load, so this
spike does not load them (see ADR-0136). AlexNet was still probed:
``.scratch/p2-074/bvlcalexnet-12.onnx`` (ONNX Model Zoo, 243.9 MB)
was downloaded for a cross-check and set aside — its channels
(64/192/384/256/256) do not match the VGG lin weights.

Method (official LPIPS v0.1, richzhang/PerceptualSimilarity, BSD-2-Clause;
cross-checked against lpips-nnx 0.1.0, which claims exact match):
- input RGB in [-1, +1]; ScalingLayer (x - shift) / scale with
  shift [-0.030, -0.088, -0.188], scale [0.458, 0.448, 0.450]
- VGG16 features relu1_2, relu2_2, relu3_3, relu4_3, relu5_3
  (torchvision features indices 3, 8, 15, 22, 29)
- per-layer: L2-normalize activations along channels (eps 1e-10),
  squared difference, 1x1 linear weight per channel, spatial mean
- LPIPS = sum over the 5 layers (lower = more similar; 0 identical)

SSIM is the engine's own convention (scripts/gen_ssim_vectors.py,
P2-071/ADR-0133): 11x11 gaussian window sigma 1.5, edge replicate,
luminance, C1=(0.01*255)^2, C2=(0.03*255)^2; --validate-ssim checks
it against the committed ssim-vectors.json to 4 decimals.

Eval images are 256x256 (the 512 clean fixture resized; LPIPS is
resolution-sensitive and VGG16 at 512 is ~4x the cost on this VM —
the comparison is between metrics on the same pixels, so the size
choice does not bias the disagreement question). LaMa inpaint uses
the pinned lama_fp32.onnx (P2-045 probe box, scaled to 256).

Usage:
  lpips_spike.py --build-model [--safetensors PATH] [--out PATH]
  lpips_spike.py --validate-ssim
  lpips_spike.py --eval [--model PATH] [--lin-weights PATH] [--out PATH]
Needs: onnxruntime, onnx, numpy, pillow, safetensors (scratch venv,
not a repo dep). The .pth files are NEVER loaded (pickle).
"""
from __future__ import annotations

import argparse
import io
import json
import math
import sys
import time
import zipfile
from pathlib import Path

import numpy as np
import onnxruntime as ort
from PIL import Image, ImageFilter

REPO = Path(__file__).resolve().parent.parent
SCRATCH = REPO / ".scratch" / "p2-074"
FIXTURE = REPO / "fixtures" / "images" / "img-512-png-clean.png"
LAMA = REPO / ".scratch" / "p2-045" / "lama_fp32.onnx"
LIN_NPZ = SCRATCH / "lpips_lins.npz"
VGG_MODEL = SCRATCH / "lpips_vgg16.onnx"

# torchvision VGG16 features layout: (index, out_channels); taps are the
# relu indices 3, 8, 15, 22, 29 (official vgg16 slices [0:4],[4:9],[9:16],
# [16:23],[23:30]); pools at 4, 9, 16, 23 (30, after relu5_3, not needed).
CONV_INDICES = [0, 2, 5, 7, 10, 12, 14, 17, 19, 21, 24, 26, 28]
TAP_INDICES = [3, 8, 15, 22, 29]
CHANNELS = [64, 128, 256, 512, 512]

SHIFT = np.array([-0.030, -0.088, -0.188], dtype=np.float64)
SCALE = np.array([0.458, 0.448, 0.450], dtype=np.float64)

# --- SSIM (verbatim convention from scripts/gen_ssim_vectors.py) ---
SIGMA = 1.5
WINDOW = 11
C1 = (0.01 * 255) ** 2
C2 = (0.03 * 255) ** 2


def _kernel():
    half = WINDOW // 2
    xs = np.arange(-half, half + 1, dtype=np.float64)
    k = np.exp(-(xs ** 2) / (2 * SIGMA ** 2))
    return k / k.sum()


def _blur(img, k):
    half = len(k) // 2
    padded = np.pad(img, ((0, 0), (half, half)), mode="edge")
    tmp = np.zeros_like(img)
    for i, w in enumerate(k):
        tmp += w * padded[:, i:i + img.shape[1]]
    padded = np.pad(tmp, ((half, half), (0, 0)), mode="edge")
    out = np.zeros_like(img)
    for i, w in enumerate(k):
        out += w * padded[i:i + img.shape[0], :]
    return out


def ssim_map(a, b):
    k = _kernel()
    mux, muy = _blur(a, k), _blur(b, k)
    varx = np.maximum(_blur(a * a, k) - mux * mux, 0.0)
    vary = np.maximum(_blur(b * b, k) - muy * muy, 0.0)
    cov = _blur(a * b, k) - mux * muy
    num = (2 * mux * muy + C1) * (2 * cov + C2)
    den = (mux * mux + muy * muy + C1) * (varx + vary + C2)
    return num / den


def _luma(rgb):
    return rgb.astype(np.float64) @ np.array([0.299, 0.587, 0.114])


def ssim_full(a, b):
    return float(ssim_map(_luma(a), _luma(b)).mean())


def ssim_complement(a, b, mask):
    m = ssim_map(_luma(a), _luma(b))
    comp = mask < 128
    if not comp.any():
        return float("nan")
    return float(m[comp].mean())


def psnr(a, b):
    mse = float(np.mean((a.astype(np.float64) - b.astype(np.float64)) ** 2))
    return float("inf") if mse == 0 else 10.0 * math.log10(255.0 ** 2 / mse)


def psnr_complement(a, b, mask):
    comp = mask < 128
    if not comp.any():
        return float("nan")
    return psnr(a[comp], b[comp])


# --- VGG16 ONNX build (from timm safetensors, torchvision weights) ---
def build_model(safetensors_path, out_path):
    import onnx
    from onnx import TensorProto, helper
    from safetensors import safe_open

    with safe_open(str(safetensors_path), framework="numpy") as f:
        tensors = {k: f.get_tensor(k) for k in f.keys()}

    nodes, inits = [], []
    prev = "X"
    tap_outputs = []
    # features walk: conv+relu pairs at CONV_INDICES, maxpool after taps
    pool_after = {3: "pool1", 8: "pool2", 15: "pool3", 22: "pool4"}
    for idx in CONV_INDICES:
        w = tensors[f"features.{idx}.weight"].astype(np.float32)
        b = tensors[f"features.{idx}.bias"].astype(np.float32)
        wname, bname = f"conv{idx}.weight", f"conv{idx}.bias"
        inits.append(helper.make_tensor(wname, TensorProto.FLOAT, list(w.shape), w.tobytes(), raw=True))
        inits.append(helper.make_tensor(bname, TensorProto.FLOAT, list(b.shape), b.tobytes(), raw=True))
        cout = f"conv{idx}"
        nodes.append(helper.make_node("Conv", [prev, wname, bname], [cout], pads=[1, 1, 1, 1], kernel_shape=[3, 3]))
        rout = f"relu{idx + 1}"
        nodes.append(helper.make_node("Relu", [cout], [rout]))
        prev = rout
        if idx + 1 in TAP_INDICES:
            tap_outputs.append(rout)
        if idx + 1 in pool_after:
            pout = pool_after[idx + 1]
            nodes.append(helper.make_node("MaxPool", [prev], [pout], kernel_shape=[2, 2], strides=[2, 2]))
            prev = pout

    graph = helper.make_graph(
        nodes,
        "lpips_vgg16_features",
        [helper.make_tensor_value_info("X", TensorProto.FLOAT, [None, 3, None, None])],
        [helper.make_tensor_value_info(t, TensorProto.FLOAT, [None, c, None, None])
         for t, c in zip(tap_outputs, CHANNELS)],
        initializer=inits,
    )
    model = helper.make_model(graph, producer_name="lpips-spike-p2-074",
                              opset_imports=[helper.make_opsetid("", 13)], ir_version=8)
    onnx.checker.check_model(model)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    onnx.save(model, str(out_path))
    return {"model": str(out_path), "size_mb": round(out_path.stat().st_size / 1e6, 1),
            "taps": tap_outputs, "channels": CHANNELS}


def load_lin_weights(npz_path):
    with np.load(npz_path, allow_pickle=False) as d:
        keys = sorted(d.files)
        assert keys == ["lin0", "lin1", "lin2", "lin3", "lin4"], keys
        w = [d[f"lin{i}"].astype(np.float64).reshape(-1) for i in range(5)]
    assert [len(x) for x in w] == CHANNELS, [len(x) for x in w]
    assert all((x > 0).all() for x in w), "lin weights must be positive"
    return w


class Lpips:
    def __init__(self, model_path, lin_weights):
        so = ort.SessionOptions()
        so.intra_op_num_threads = 2
        so.inter_op_num_threads = 1
        self.sess = ort.InferenceSession(str(model_path), so, providers=["CPUExecutionProvider"])
        self.out_names = [o.name for o in self.sess.get_outputs()]
        self.lin = lin_weights
        assert len(self.out_names) == 5, self.out_names

    def features(self, img_nchw):
        # img_nchw: float64 [1,3,H,W] in [0,1] -> [-1,1] -> scaling -> run
        x = (img_nchw * 2.0 - 1.0 - SHIFT[None, :, None, None]) / SCALE[None, :, None, None]
        return self.sess.run(self.out_names, {"X": x.astype(np.float32)})

    def distance(self, a_nchw, b_nchw):
        feats_a = self.features(a_nchw)
        feats_b = self.features(b_nchw)
        total = 0.0
        for la, lb, w in zip(feats_a, feats_b, self.lin):
            na = la.astype(np.float64)
            nb = lb.astype(np.float64)
            na = na / (np.sqrt((na ** 2).sum(axis=1, keepdims=True)) + 1e-10)
            nb = nb / (np.sqrt((nb ** 2).sum(axis=1, keepdims=True)) + 1e-10)
            diff = (na - nb) ** 2
            weighted = (diff * w[None, :, None, None]).sum(axis=1, keepdims=True)
            total += float(weighted.mean())
        return total


def run_lama(model_path, img_nchw, mask_nchw):
    sess = ort.InferenceSession(str(model_path), providers=["CPUExecutionProvider"])
    t0 = time.monotonic()
    out = sess.run(None, {"image": img_nchw, "mask": mask_nchw})[0]
    wall = time.monotonic() - t0
    return out, wall


def shift_img(rgb, dx, dy):
    out = np.pad(rgb, ((dy, 0), (0, 0), (0, 0)), mode="edge") if dy > 0 else rgb
    out = np.pad(out, ((0, 0), (0, dx), (0, 0)), mode="edge") if dx > 0 else out
    h, w, _ = rgb.shape
    return out[dy:dy + h, dx:dx + w]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--build-model", action="store_true")
    ap.add_argument("--validate-ssim", action="store_true")
    ap.add_argument("--eval", action="store_true")
    ap.add_argument("--safetensors", type=Path, default=SCRATCH / "vgg16.safetensors")
    ap.add_argument("--model", type=Path, default=VGG_MODEL)
    ap.add_argument("--lin-weights", type=Path, default=LIN_NPZ)
    ap.add_argument("--out", type=Path, default=REPO / "docs" / "eval" / "lpips-spike-p2-074.md")
    args = ap.parse_args()

    if args.build_model:
        info = build_model(args.safetensors, args.model)
        print(json.dumps(info, indent=2))
        return 0

    if args.validate_ssim:
        sys.path.insert(0, str(REPO / "scripts"))
        import gen_ssim_vectors as gsv
        vec = json.loads((REPO / "crates" / "engine" / "tests" / "fixtures" / "ssim-vectors.json").read_text())
        # Rebuild each committed case exactly as gen_ssim_vectors.main() does.
        g = gsv.gradient(64, 64)
        n = gsv.lcg_noise(64, 64, 42)
        mask = np.zeros((64, 64))
        mask[20:44, 20:44] = 255.0
        b_in = g.copy()
        b_in[20:44, 20:44] = 255.0 - b_in[20:44, 20:44]
        b_out = g.copy()
        b_out[0:10, 0:10] = 255.0 - b_out[0:10, 0:10]
        rebuilt = {
            "identical_gradient": (g, g.copy(), None),
            "black_vs_white": (np.zeros((32, 32)), np.full((32, 32), 255.0), None),
            "gradient_vs_gradient_plus10": (g, np.minimum(g + 10, 255), None),
            "gradient_vs_checker": (g, gsv.checker(64, 64), None),
            "noise_vs_noise_shifted": (n, np.roll(n, 1, axis=1), None),
            "noise_vs_independent_noise": (n, gsv.lcg_noise(64, 64, 1337), None),
            "sine_vs_sine_phase": (gsv.sine(96, 80, 0), gsv.sine(96, 80, 3), None),
            "small_16x16_gradient": (gsv.gradient(16, 16), np.minimum(gsv.gradient(16, 16) + 25, 255), None),
            "complement_damage_inside_mask": (g, b_in, mask),
            "complement_damage_outside_mask": (g, b_out, mask),
        }
        bad = 0
        for case in vec["cases"]:
            a, b, m = rebuilt[case["name"]]
            got = float(ssim_map(a, b).mean()) if m is None else float(ssim_map(a, b)[m < 128].mean())
            exp = case["expected"]
            ok = abs(got - exp) < 5e-5
            print(f"{case['name']}: got {got:.6f} expected {exp:.6f} {'OK' if ok else 'MISMATCH'}")
            bad += 0 if ok else 1
        print("validate-ssim: %d/%d match, %d mismatches" % (len(vec["cases"]) - bad, len(vec["cases"]), bad))
        return 1 if bad else 0

    if args.eval:
        return run_eval(args)
    ap.print_help()
    return 2


def run_eval(args):
    clean512 = np.asarray(Image.open(FIXTURE).convert("RGB"))
    clean = np.asarray(Image.fromarray(clean512).resize((256, 256), Image.LANCZOS))
    y0, x0, y1, x1 = 110, 100, 140, 160  # P2-045 probe box scaled to 256
    mask = np.zeros((256, 256), dtype=np.uint8)
    mask[y0:y1, x0:x1] = 255
    marked = clean.copy()
    marked[y0:y1, x0:x1] = (20, 20, 20)

    rng = np.random.default_rng(20261216)
    pairs = {}

    def add(name, img):
        pairs[name] = np.asarray(img, dtype=np.uint8)

    add("identical", clean)
    add("shift+1px", shift_img(clean, 1, 0))
    add("shift+2px", shift_img(clean, 2, 0))
    add("blur-s1", np.asarray(Image.fromarray(clean).filter(ImageFilter.GaussianBlur(1))))
    add("blur-s2", np.asarray(Image.fromarray(clean).filter(ImageFilter.GaussianBlur(2))))
    add("noise-s5", np.clip(clean.astype(np.float64) + rng.normal(0, 5, clean.shape), 0, 255))
    add("noise-s15", np.clip(clean.astype(np.float64) + rng.normal(0, 15, clean.shape), 0, 255))
    add("bright+10pct", np.clip(clean.astype(np.float64) * 1.10, 0, 255))
    buf = io.BytesIO()
    Image.fromarray(clean).save(buf, format="JPEG", quality=90)
    add("jpeg-q90", np.asarray(Image.open(io.BytesIO(buf.getvalue())).convert("RGB")))
    buf = io.BytesIO()
    Image.fromarray(clean).save(buf, format="JPEG", quality=70)
    add("jpeg-q70", np.asarray(Image.open(io.BytesIO(buf.getvalue())).convert("RGB")))
    # inpaint-region fills (the gate question: does SSIM pass a bad fill?)
    flat = marked.copy()
    ring = clean[max(0, y0 - 8):y0, x0:x1].reshape(-1, 3).mean(axis=0)
    flat[y0:y1, x0:x1] = ring.astype(np.uint8)
    add("flat-fill", flat)
    tone = marked.copy()
    tone[y0:y1, x0:x1] = np.clip(clean[y0:y1, x0:x1].astype(np.float64) + 25, 0, 255).astype(np.uint8)
    add("tone-shift-fill", tone)
    checker = marked.copy()
    yy, xx = np.mgrid[y0:y1, x0:x1]
    checker[y0:y1, x0:x1] = np.where(((xx // 4 + yy // 4) % 2)[..., None] == 0, 200, 40).astype(np.uint8)
    add("checker-fill", checker)
    # real LaMa inpaint (pinned model, P2-045 probe contract): LaMa takes
    # fixed 512x512 inputs, so inpaint at 512 and resize the composite
    # to 256 for the metric comparison.
    y50, x50, y51, x51 = 220, 200, 280, 320
    marked512 = clean512.copy()
    marked512[y50:y51, x50:x51] = (20, 20, 20)
    img_in = (marked512.transpose(2, 0, 1)[None] / 255.0).astype(np.float32)
    mask_in = np.zeros((1, 1, 512, 512), dtype=np.float32)
    mask_in[:, :, y50:y51, x50:x51] = 1.0
    t0 = time.monotonic()
    out, lama_wall = run_lama(LAMA, img_in, mask_in)
    raw = out[0].transpose(1, 2, 0)
    if raw.max() > 1.5:
        raw = raw / 255.0
    pred = np.clip(raw, 0, 1)
    comp512 = marked512.copy()
    comp512[y50:y51, x50:x51] = (pred[y50:y51, x50:x51] * 255).round().astype(np.uint8)
    comp = np.asarray(Image.fromarray(comp512).resize((256, 256), Image.LANCZOS))
    add("lama-inpaint", comp)
    lama_total = time.monotonic() - t0

    lp = Lpips(args.model, load_lin_weights(args.lin_weights))
    rows = []
    t_lp = 0.0
    for name, img in pairs.items():
        a = (clean.transpose(2, 0, 1)[None] / 255.0).astype(np.float64)
        b = (img.transpose(2, 0, 1)[None] / 255.0).astype(np.float64)
        t1 = time.monotonic()
        d = lp.distance(a, b)
        t_lp += time.monotonic() - t1
        s_full = ssim_full(clean, img)
        s_comp = ssim_complement(clean, img, mask)
        p_full = psnr(clean, img)
        p_comp = psnr_complement(clean, img, mask)
        gate = "PASS" if (s_comp >= 0.98 and p_comp >= 38.0) else "FAIL"
        rows.append({"pair": name, "ssim_full": round(s_full, 4), "ssim_comp": round(s_comp, 4),
                     "psnr_full": round(p_full, 2) if p_full != float("inf") else "inf",
                     "psnr_comp": round(p_comp, 2) if p_comp != float("inf") else "inf",
                     "lpips": round(d, 4), "gate": gate})
        print(f"{name:16s} ssim_c={s_comp:.4f} psnr_c={p_comp if p_comp != float('inf') else 'inf'} lpips={d:.4f} gate={gate}")

    report = {
        "fixture": "fixtures/images/img-512-png-clean.png resized 256x256 (LANCZOS)",
        "mask_box_256": [y0, x0, y1, x1],
        "lpips_model": "VGG16 features from timm/vgg16.tv_in1k safetensors "
                       "(sha256 57b026918159a6bf9faf8405c3a551903768e7138989d9c6224a14227203fad8), "
                       "lin weights lpips-nnx 0.1.0 lpips_lins.npz (1472 params)",
        "lpips_wall_s_per_pair_mean": round(t_lp / len(rows), 2),
        "lama_wall_s": round(lama_total, 2),
        "rows": rows,
    }
    (SCRATCH / "lpips-spike-results.json").write_text(json.dumps(report, indent=2) + "\n")

    lines = ["# LPIPS optional spike eval (P2-074)",
             "",
             "> Generated by `scripts/lpips_spike.py` (ADR-0136) on 2026-12-16. "
             "LPIPS-VGG (official v0.1 formula; VGG16 trunk from timm/vgg16.tv_in1k "
             "safetensors, sha256 57b02691...fad8; lin weights from lpips-nnx 0.1.0 "
             "`lpips_lins.npz`, 1472 params, BSD-2-Clause). Fixture: "
             "`fixtures/images/img-512-png-clean.png` resized to 256x256 (LANCZOS); "
             "mask box y 110..140, x 100..160 (P2-045 probe box scaled). SSIM is the "
             "engine's gaussian SSIM (P2-071); PSNR complement over mask<128; gate = "
             "SSIM-comp >= 0.98 AND PSNR-comp >= 38 dB (quality policy §2). LPIPS has "
             "no floor in this spike — it is reported, not gated. Lower LPIPS = more similar.",
             "",
             "| pair | SSIM full | SSIM comp | PSNR full | PSNR comp | LPIPS | gate |",
             "| --- | --- | --- | --- | --- | --- | --- |"]
    for r in rows:
        lines.append(f"| {r['pair']} | {r['ssim_full']} | {r['ssim_comp']} | {r['psnr_full']} | "
                     f"{r['psnr_comp']} | {r['lpips']} | {r['gate']} |")
    lines += ["",
              "## Notes",
              "",
              f"- LPIPS wall: mean {report['lpips_wall_s_per_pair_mean']} s per pair (2 VGG16 forwards at 256x256, CPU, this VM); LaMa inpaint {report['lama_wall_s']} s for reference.",
              "- Identical images score LPIPS 0.0000 by construction (same features, zero diff) — the sanity leg.",
              "- See ADR-0136 for the verdict, the flag design, and what is NOT decided here.",
              ""]
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text("\n".join(lines))
    print("wrote", args.out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
