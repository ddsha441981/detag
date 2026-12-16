#!/usr/bin/env python3
"""Generate committed PSNR reference vectors (P2-072, ADR-0134).

Independent numpy implementation of the exact convention the Rust
`psnr` / `psnr_complement` in crates/engine/src/metrics.rs must
match to 4 decimals:

- luminance (grayscale) inputs, values 0..255 as float64
- MSE = mean squared difference over the selected pixels
  (all pixels, or mask-complement pixels mask < 128)
- PSNR = 10 * log10(255^2 / MSE) dB; MSE == 0 -> +inf, stored as
  the string "inf" (JSON has no infinity literal)

Test images are defined by formula (same set as the P2-071 SSIM
vectors) so the Rust test reconstructs byte-identical pixels; only
the expected scores are stored.

Usage: python3 scripts/gen_psnr_vectors.py
Writes crates/engine/tests/fixtures/psnr-vectors.json
"""

import json
import math
import os

import numpy as np


def psnr(a, b, mask=None):
    diff = a - b
    if mask is None:
        mse = float((diff * diff).mean())
    else:
        sel = diff[mask < 128]
        mse = float((sel * sel).mean())
    if mse == 0.0:
        return math.inf
    return 10.0 * math.log10(255.0**2 / mse)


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
        expected = psnr(a, b, mask)
        cases.append(
            {
                "name": name,
                "kind": "full" if mask is None else "complement",
                "width": int(a.shape[1]),
                "height": int(a.shape[0]),
                "expected": "inf" if math.isinf(expected) else round(expected, 6),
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
    # Complement: damage inside the mask must not move the score
    # (stays +inf); damage outside must.
    b = g.copy()
    b[20:44, 20:44] = 255.0 - b[20:44, 20:44]
    mask = np.zeros((64, 64))
    mask[20:44, 20:44] = 255.0
    add("complement_damage_inside_mask", g, b, mask)
    b2 = g.copy()
    b2[0:10, 0:10] = 255.0 - b2[0:10, 0:10]
    add("complement_damage_outside_mask", g, b2, mask)
    # Complement with a uniform +10 shift outside a half mask:
    # MSE over the complement is the saturated-add MSE, not 100.
    half = np.zeros((64, 64))
    half[:, 32:] = 255.0
    add("complement_half_mask_plus10", g, np.minimum(g + 10, 255), half)

    out = {
        "convention": "PSNR = 10*log10(255^2/MSE) dB on luminance; "
        "MSE over all pixels (full) or mask<128 pixels (complement); "
        "MSE==0 -> +inf stored as \"inf\"",
        "generator": "scripts/gen_psnr_vectors.py (P2-072, ADR-0134)",
        "cases": cases,
    }
    path = os.path.join(
        os.path.dirname(__file__),
        "..",
        "crates",
        "engine",
        "tests",
        "fixtures",
        "psnr-vectors.json",
    )
    with open(path, "w") as f:
        json.dump(out, f, indent=2)
        f.write("\n")
    for c in cases:
        print(c["name"], c["kind"], c["expected"])


if __name__ == "__main__":
    main()
