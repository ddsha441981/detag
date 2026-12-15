#!/usr/bin/env python3
"""Generate committed SSIM reference vectors (P2-071, ADR-0133).

Independent numpy implementation of the exact convention the Rust
`ssim_gaussian` / `ssim_gaussian_complement` in
crates/engine/src/metrics.rs must match to 4 decimals:

- luminance (grayscale) inputs, values 0..255 as float64
- 11x11 gaussian window, sigma 1.5, separable, kernel normalised
- edge handling: replicate (clamp indices), no renormalisation
  (the clamped samples carry their full kernel weight)
- local stats: mu = G(x), var = G(x^2) - mu^2 (clamped at 0),
  cov = G(xy) - mu_x*mu_y
- SSIM map = (2*mu_x*mu_y + C1)(2*cov + C2) /
             ((mu_x^2 + mu_y^2 + C1)(var_x + var_y + C2))
  with C1 = (0.01*255)^2, C2 = (0.03*255)^2
- score = mean of the map, or mean over mask-complement pixels
  (mask < 128) for the complement variant

Test images are defined by formula so the Rust test reconstructs
byte-identical pixels; only the expected scores are stored.

Usage: python3 scripts/gen_ssim_vectors.py
Writes crates/engine/tests/fixtures/ssim-vectors.json
"""

import json
import math
import os

import numpy as np

SIGMA = 1.5
WINDOW = 11
C1 = (0.01 * 255) ** 2
C2 = (0.03 * 255) ** 2


def kernel():
    half = WINDOW // 2
    xs = np.arange(-half, half + 1, dtype=np.float64)
    k = np.exp(-(xs**2) / (2 * SIGMA**2))
    return k / k.sum()


def blur(img, k):
    half = len(k) // 2
    # horizontal, edge replicate
    padded = np.pad(img, ((0, 0), (half, half)), mode="edge")
    tmp = np.zeros_like(img)
    for i, w in enumerate(k):
        tmp += w * padded[:, i : i + img.shape[1]]
    # vertical, edge replicate
    padded = np.pad(tmp, ((half, half), (0, 0)), mode="edge")
    out = np.zeros_like(img)
    for i, w in enumerate(k):
        out += w * padded[i : i + img.shape[0], :]
    return out


def ssim_map(a, b):
    k = kernel()
    mux, muy = blur(a, k), blur(b, k)
    varx = np.maximum(blur(a * a, k) - mux * mux, 0.0)
    vary = np.maximum(blur(b * b, k) - muy * muy, 0.0)
    cov = blur(a * b, k) - mux * muy
    num = (2 * mux * muy + C1) * (2 * cov + C2)
    den = (mux * mux + muy * muy + C1) * (varx + vary + C2)
    return num / den


def gradient(w, h):
    return np.array(
        [[(x * 3 + y * 7) % 256 for x in range(w)] for y in range(h)],
        dtype=np.float64,
    )


def checker(w, h, cell=8):
    return np.array(
        [
            [255.0 if ((x // cell) + (y // cell)) % 2 else 0.0 for x in range(w)]
            for y in range(h)
        ],
        dtype=np.float64,
    )


def lcg_noise(w, h, seed):
    state = seed
    out = np.zeros((h, w), dtype=np.float64)
    for y in range(h):
        for x in range(w):
            state = (1103515245 * state + 12345) % (2**31)
            out[y, x] = (state >> 16) % 256
    return out


def sine(w, h, phase):
    return np.array(
        [
            [
                round(127.5 + 127.5 * math.sin((x + phase) / 9.0) * math.cos(y / 11.0))
                for x in range(w)
            ]
            for y in range(h)
        ],
        dtype=np.float64,
    )


def main():
    cases = []

    def add(name, a, b, mask=None):
        m = ssim_map(a, b)
        if mask is None:
            expected = float(m.mean())
            kind = "full"
        else:
            expected = float(m[mask < 128].mean())
            kind = "complement"
        cases.append(
            {
                "name": name,
                "kind": kind,
                "width": int(a.shape[1]),
                "height": int(a.shape[0]),
                "expected": round(expected, 6),
            }
        )

    g = gradient(64, 64)
    add("identical_gradient", g, g.copy())
    add("black_vs_white", np.zeros((32, 32)), np.full((32, 32), 255.0))
    add("gradient_vs_gradient_plus10", g, np.minimum(g + 10, 255))
    add("gradient_vs_checker", g, checker(64, 64))
    n = lcg_noise(64, 64, 42)
    add("noise_vs_noise_shifted", n, np.roll(n, 1, axis=1))
    add("noise_vs_independent_noise", n, lcg_noise(64, 64, 1337))
    add("sine_vs_sine_phase", sine(96, 80, 0), sine(96, 80, 3))
    add("small_16x16_gradient", gradient(16, 16), np.minimum(gradient(16, 16) + 25, 255))
    # Complement: damage inside the mask must not move the score;
    # damage outside must.
    b = g.copy()
    b[20:44, 20:44] = 255.0 - b[20:44, 20:44]
    mask = np.zeros((64, 64))
    mask[20:44, 20:44] = 255.0
    add("complement_damage_inside_mask", g, b, mask)
    b2 = g.copy()
    b2[0:10, 0:10] = 255.0 - b2[0:10, 0:10]
    add("complement_damage_outside_mask", g, b2, mask)

    out = {
        "convention": "11x11 gaussian sigma=1.5 separable, edge-replicate, "
        "C1=(0.01*255)^2 C2=(0.03*255)^2, mean of SSIM map "
        "(complement: mask<128 pixels only)",
        "generator": "scripts/gen_ssim_vectors.py (P2-071, ADR-0133)",
        "cases": cases,
    }
    path = os.path.join(
        os.path.dirname(__file__),
        "..",
        "crates",
        "engine",
        "tests",
        "fixtures",
        "ssim-vectors.json",
    )
    with open(path, "w") as f:
        json.dump(out, f, indent=2)
        f.write("\n")
    for c in cases:
        print(c["name"], c["kind"], c["expected"])


if __name__ == "__main__":
    main()
