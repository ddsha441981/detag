# Inpainting guide — pipeline, knobs, backend selection, determinism, memory

> P2-058 (docs, Phase 2, E2.5 inpainting). Status: guide committed 2026-12-12.
> Source of truth for every claim below is the code it cites; where a
> number lives in code, the constant is named so a drift check can find it.
> The pieces this guide documents are P2-045–P2-057 (ADRs 0107–0119).
> The chain is library code today — the E2.8 facade (P2-081+) owns wiring
> it into jobs, and Phase 3 wires it into the pipeline (the parse-only
> precedent). Requirements: FR-D-02, FR-D-05, FR-D-06; quality floors from
> `docs/02-REQUIREMENTS/04-quality-policy.md` (SSIM >= 0.98, PSNR >= 38 dB,
> VMAF >= 93 on unmasked pixels).

## 1. Pipeline diagram

```
decoded image + mask (Decoded space, mask dilated beyond the mark)
        |
        |  P2-052 backend policy (backend.rs, ADR-0114) — pure function:
        |  force > empty mask > LaMa-unavailable geometry gate > LaMa
        v
  +-------------+        +------------------+
  | LaMa (P2-045)|        | Telea (P2-047)   |
  | big-lama ONNX|        | pure-Rust fast   |
  | fixed 512x512|        | marching, no     |
  +------+------+        | model, no ort    |
         |               +--------+---------+
         |  mask area > 16,384 px |  honest geometry gate:
         |  or quality retry      |  max fill distance 64 px,
         v  (P2-050, ADR-0112)    |  boundary stddev <= 16
  +-------------+                 |
  | tile engine |                 |
  | (P2-046)    |                 |
  | 512 px tiles|                 |
  | + 64 px     |                 |
  | context pad,|                 |
  | cosine      |                 |
  | feather     |                 |
  +------+------+                 |
         |                        |
         +-----------+------------+
                     v
        fill (bit-exact outside the mask by construction)
                     |
                     |  P2-048 colour match (colormatch.rs, ADR-0110):
                     |  Lab mean/std transfer from the 16 px ring
                     v
                     |  P2-049 paste-back (composite.rs, ADR-0111):
                     |  feathered blend (radius 3) or Poisson-lite
                     v
        composited image -> quality gates -> encode (E2.6)
```

Rules that hold at every stage:

- **Outside-mask pixels are bit-exact** through the fill and the colour
  match (the P2-045 composite rule). Paste-back feathering is the one
  exception: pixels up to `feather_radius_px` OUTSIDE the mask may change
  by up to ~2% (ADR-0082/0111 contract); Poisson-lite mode writes only
  inside the mask. The unmasked quality floors therefore hold by
  construction, not by luck — the golden suite (P2-057, ADR-0119) proves
  it per fixture (unmasked PSNR inf, SSIM 0.9953–0.9998).
- **The mask must be dilated beyond the mark** before the chain runs.
  Feathering blends whatever is inside the mask; an undilated mask blends
  mark pixels back in (measured seam 54–91 undilated vs 1–42 dilated,
  ADR-0119). The golden fixtures dilate 6 px.
- **Fail closed, never degrade silently.** No viable backend, a breached
  memory cap, or a failed geometry gate fails the job as
  `quality_failed` / PF-4005 with the reason — below-floor output never
  ships (quality policy §1.4; the INT8 spike, ADR-0118, is the same rule
  applied to a model variant).

## 2. The stages

### 2.1 LaMa runner (P2-045, ADR-0107) — `crates/engine/src/inpaint.rs`

The big-lama ONNX model through the P2-033 `OrtRuntime`. Input is FIXED
512x512 (`MODEL_SIZE`): preprocess scales the max side to 512, black-pads
the other side, RGB/255 + mask binarized to 0/1, NCHW f32; postprocess
clips/rounds to u8, crops the pad, resizes back, composites (model pixels
inside the mask, original outside). Any other size goes through the
resize/pad path — native resolution for large images is the tile engine's
job, not the runner's. The model file is pinned in `models/registry.json`
and sha-verified at boot; a missing/unregistered model fails closed.

### 2.2 Tile engine (P2-046, ADR-0108) — `crates/engine/src/tile_engine.rs`

Executes a `TilePlan` (P2-016 planner: tile <= 1024, overlap 64, blend
margin 32). Each tile is padded with 64 px of surrounding context
(`DEFAULT_CONTEXT_PAD`, clamped at the image edge), cropped, run through
the tile function, cropped back, and accumulated into an f32 canvas with
a per-pixel cosine-feather weight (ramp `0.5*(1-cos(pi*d/margin))` on
edges with an overlapping neighbour; complementary ramps sum to 1, so no
seams). The context pad is load-bearing: a fully-masked tile crop leaves
the model nothing but black padding and it hallucinates (masked PSNR
6.06 dB without pad vs the 38 dB bar with it, ADR-0108). A masked pixel
with zero total weight errors `UncoveredMaskPixel` — fail closed.

### 2.3 Telea fallback (P2-047, ADR-0109) — `crates/engine/src/fallback.rs`

Deterministic fast-marching (Telea 2004) in pure Rust: no model, no ONNX
runtime. It fills inward from the known boundary, each pixel a weighted
average of already-filled neighbours within `radius` (default 5). The
honest gate is hole geometry: deepest pixel farther than
`max_fill_distance_px` (64) from known content, or boundary-ring stddev
above `max_boundary_stddev` (16), returns `QualityFail` instead of a
doomed fill. With ground truth (tests/eval) the masked PSNR/SSIM must
clear the same floors (38 dB / 0.98).

### 2.4 Colour match (P2-048, ADR-0110) — `crates/engine/src/colormatch.rs`

Corrects only the LOW FREQUENCY of the fill: per-channel mean/std of the
filled region matched to the surrounding ring (16 px, Chebyshev) in CIE
L*a*b*. Detail is preserved; only DC level and gain move. Gain is clamped
to [0.25, 4.0] and forced to 1.0 when either side's stddev is below 1.0
(a flat ring must never amplify a textured fill). Empty mask or empty
ring is a no-op.

### 2.5 Paste-back (P2-049, ADR-0111) — `crates/engine/src/composite.rs`

Replaces the hard 1 px composite edge. Feather mode (default): clean the
mask (morph open -> close), Gaussian-feather it, alpha-blend (convex
combination — no channel can overshoot). Poisson-lite (opt-in): the
feathered blend seeds a fixed-budget (200 iteration) Jacobi Poisson solve
inside the cleaned mask, guidance = fill gradients, Dirichlet boundary =
original at the mask edge; writes only inside the mask.

### 2.6 Hi-res mode (P2-050, ADR-0112) — `crates/engine/src/hires.rs`

When mask area exceeds 16,384 px (128x128,
`DEFAULT_MASK_AREA_THRESHOLD_PX`), the fill runs tiled at 512 px tiles
(near-native) instead of the single-pass 512 downscale; the quality
policy §4 auto-retry always routes through this stronger plan, with an
8 px retry feather and a 16 px multi-scale blur sigma.

## 3. Backend selection (P2-052, ADR-0114) — `crates/engine/src/backend.rs`

A pure function of hole shape, image resolution, and operator flags. It
loads no model and reads no global state. Rules in priority order:

1. **Operator force wins** (`BackendFlags::force`, the future P2-084 CLI
   `--backend`): over availability AND geometry; the caller fails closed
   if the forced backend cannot run.
2. **Empty mask** needs no fill: the available backend, preferring LaMa.
3. **LaMa unavailable**: the hole must pass the Telea geometry gate
   (§2.3); otherwise NO backend is viable (`backend: None`) and the job
   fails as `quality_failed` with the reason.
4. **LaMa available**: LaMa, the primary. It attempts every hole; its
   failure mode is absence, not geometry.

Resolution is recorded on the decision for the report but does not change
the backend in v1: Telea measured ~9 µs/masked px with no cost cliff
(810k-px hole in 7.5 s ≈ one LaMa single-pass), and LaMa's cost is
resolution-independent (fixed-512 per tile). If a future hole shows a
cliff, the budget gate (§5) owns it, not this policy.

## 4. Knob table

Operator knobs are `PF_` env vars only (no secrets, defaults in
`.env.example`, runbook rows generated by `just gen-config-table`):

| Env var | Default | Effect |
| --- | --- | --- |
| `PF_ENGINE_MODELS_DIR` | `./models` | Directory holding the pinned model files (registry sha-verified). |
| `PF_ENGINE_INPAINT_FP16` | `false` | Selects the `big-lama-fp16` registry entry (a different file, never a runtime conversion). No fp16 entry pinned yet — `true` fails closed (ADR-0107). |
| `PF_ENGINE_GPU` | `0` | `> 0` requests the CUDA provider; ALSO needs a build with the opt-in `gpu` cargo feature on a GPU host. Without the feature it fails closed, never a silent CPU fallback (P2-055, ADR-0117). CPU is the default supported path. |
| `PF_ENGINE_GPU_SMOKE` | `0` | Test-only: `1` asserts a CUDA device is present for the flag-gated smoke. Keep `0` elsewhere. |
| `PF_ENGINE_ORT_THREADS` | `0` | Intra-op threads per ort session; `0` = auto (parallelism clamped 1..=32). Thread count is NOT part of the determinism params (§6). |
| `PF_ENGINE_ORT_ARENA` | `true` | CPU arena allocator on/off. |
| `PF_ENGINE_ORT_POOL_SIZE` | `2` | ort session pool size (1..=16) — the warm pool the GPU flag reuses. |
| `PF_ENGINE_TILES_MAX` | `1024` | Tile planner ceiling (max tile edge, px). |
| `PF_ENGINE_JOB_RSS_CAP_MB` | `2048` | Per-job hard RSS budget (256..=65536); breach fails fast PF-4005 (§5). |

Code-level config structs (not env; set by the facade, validated
fail-closed — a bad value is a config error, never a silent clamp):

| Struct | Knob | Default |
| --- | --- | --- |
| `TileEngineConfig` | `blend_margin` / `context_pad` / `max_peak_bytes` | 32 px / 64 px / 1 GiB |
| `FallbackConfig` | `radius` / `max_fill_distance_px` / `max_boundary_stddev` | 5 / 64.0 / 16.0 |
| `ColorMatchConfig` | `ring_width_px` / `min_stddev` / gain clamp | 16 / 1.0 / [0.25, 4.0] |
| `CompositeConfig` | `feather_radius_px` / `poisson_lite` / `poisson_iterations` | 3 / false / 200 |
| `HiResConfig` | `mask_area_threshold_px` / tile size / retry feather | 16,384 / 512 / 8 |
| `InpaintConfig` | `fp16` / `seed` | false / 0 (seed reserved, §6) |

Tuning a knob? Change it, re-run the golden suite (P2-057) +
`just bench` before/after, and record the ADR. A knob change that moves
a quality floor needs the calibration rerun (quality policy §"Calibration
procedure"). Threshold movement requires ADR + calibration rerun. No
exceptions.

## 5. Memory math

Three layers, cheapest first:

1. **Decode budget** (P2-007, `budget.rs`): caps what a job is expected
   to allocate; `RSS_CEILING_BYTES` = 1 GiB.
2. **Tile-engine peak estimate** (P2-046): computed BEFORE any inference;
   over `max_peak_bytes` (default 1 GiB) refuses with
   `MemoryBudgetExceeded`:
   `peak_bytes = union_area * 16 + max_padded_tile_area * 7 + 7,340,032`
   where 16 B/px is the f32 accumulator (RGB + weight) over the union
   bbox of the plan's tiles, 7 B/px is the per-tile u8 buffers, and
   7,340,032 B = `7 * 512 * 512 * 4` is the LaMa f32 tensors
   (`TILE_TENSOR_BYTES`). Worked example: a 4K image whose mask union is
   1024x1024 with one 640x640 padded tile estimates
   1,048,576*16 + 409,600*7 + 7,340,032 ≈ 27 MiB — the accumulator, not
   the model, dominates, and it scales with the MASK union, not the
   image. `peak_rss_bytes()` (Linux VmHWM) reports the real peak; the
   P2-046 strip fixture measured VmHWM 309 MB -> 860 MB.
3. **Per-job RSS cap** (P2-054, ADR-0116, `memcap.rs`): the measured
   backstop. `MemoryCap::DEFAULT_MAX_RSS_BYTES` = 2 GiB
   (`PF_ENGINE_JOB_RSS_CAP_MB=2048`), checked against CURRENT RSS
   (VmRSS — VmHWM is monotonic and one large job would poison every
   later verdict). The P2-053 bench measured a 1026 MiB process peak for
   a 4K tiled run (415 MiB after model load + the 4K f32 working set),
   so 2 GiB is ~2x the measured peak, leaving room for the facade holding
   detector + inpainter sessions at once. Breach fails fast PF-4005
   instead of OOM-killing the worker and every other in-flight job.
   Honest limit: RSS is process-wide, so with concurrent jobs the cap is
   a shared process budget; the facade (E2.8) owns attributing a breach.

Model size: the fp32 big-lama artifact is 208.0 MB. Dynamic INT8
quantization was evaluated and REJECTED (P2-056, ADR-0118): 61.9 MB but
masked PSNR 19.06 -> 7.39/6.33 dB and SSIM 0.9911 -> 0.9714/0.9721, below
the 0.98 floor, with no speed gain. Below-floor output never ships, so
fp32 stays; revisit only via static calibrated quantization or QAT
proving SSIM >= 0.98 first.

## 6. Determinism statement (FR-D-06, P2-051, ADR-0113)

**Same input + params + model version twice = bit-identical output.**
No production inpaint step is stochastic: the LaMa forward pass uses no
RNG, and Telea, colour match, paste-back (both modes), the tile blend,
and the backend policy are fixed-order, fixed-arithmetic, single-threaded
pure functions. `InpaintConfig::seed` is RESERVED, not consumed — it is
recorded for a future stochastic backend, which must wire it explicitly
and re-prove FR-D-06; the determinism test pins seed 42 hashing identical
to seed 0.

Proven end-to-end by `crates/engine/tests/determinism.rs` (one test, one
shared ort runtime, env-gated on `PF_ENGINE_MODELS_DIR`): single-pass
double-run sha256-equal, retry-shaped chain (tiled -> match_color ->
paste_back) double-run sha256-equal. Thread count is NOT part of the
params on the measured evidence — threads=1/2/auto hash identical on the
pinned model. Per-module double-run bit-identical tests also exist for
colormatch, composite, fallback, hires, and batch (across thread counts).

What determinism does NOT promise: identical output across model
versions, across backends (LaMa vs Telea fill differently by design), or
across a knob change. Those are different params, recorded in the job
report so any output can be reproduced from its record.

## 7. Quality gates + golden suite (P2-057, ADR-0119)

`crates/engine/tests/inpaint_golden.rs` (3 tests): four in-code 256x256
fixtures (flat gradient, colour strip, checker texture, colour blocks),
mask dilated 6 px beyond the mark, full chain fill -> match_color ->
paste_back. Per fixture: unmasked floors (PSNR >= 38 dB, SSIM >= 0.98),
masked PSNR/SSIM vs clean ground truth with per-fixture bars grounded in
measurement (flat 40.08 dB, strip 34.55, checker 17.50, blocks 28.46 —
texture honestly lower, the bars record it), and artifact absence via
metrics: seam `max_boundary_step`, halo ring mean abs diff <= 0.5, Lab
tone shift, mean CIE76 dE. Negative controls prove the metrics detect:
a tone-shifted hard composite fails tone/dE >3x, an undilated mask fails
seam >3x. One env-gated real-model leg (LaMa flat fixture, one test /
one runtime, skips in CI without models).

## 8. Security + compliance notes

- Inpainting runs only inside the ownership boundary: ownership
  attestation + AUP enforced before any job reaches this chain. Nothing
  in this guide authorizes removing a watermark the user does not own
  the rights to.
- Provenance-strip stays OFF, C2PA strip + SynthID removal stay gated
  OFF (research only), and no invisible-watermark removal claims are made
  anywhere in the inpainting path.
- Model files are registry-pinned and sha-verified; an unregistered or
  mismatched model fails closed. No secrets in this guide or the
  inpainting code paths (PF_ env only).
