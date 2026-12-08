# Text-det perf — P2-043 (2026-12-07)

DBNet text detection cost per resolution tier, batch scaling with the
text detector enabled, and the NFR-2 budget math. All numbers are
measured on this VM (1.5 shared CPUs — NOT the NFR-2 4 vCPU worker;
see Caveats). Full `just bench`, BENCHFULL_EXIT=0,
BENCHFULL_DONE 2026-12-07T16:39:38Z; means from the committed
`crates/engine/benches/baselines/detect.json` (19 rows).

## Method

- New benches in `crates/engine/benches/detect.rs` (ADR-0106):
  `textdet/<tier>` — `DbNetTextDetector::detect_boxes` on the decoded
  clean tier fixture (same fixtures as `pipeline/*`, worst-case full
  cost: a clean fixture exercises the whole detector, no early exit);
  `textdet_batch_4x/<tier>` — `detect_batch` over 4 copies of the
  tier fixture with the pack + `Some(detector)`.
- Model: PP-OCRv5 mobile det (`PP-OCRv5_mobile_det_infer.onnx`,
  sha-verified, via `PF_ENGINE_MODELS_DIR`), default
  `TextDetConfig` (bin 0.3 / box 0.5 / unclip 2.0 / limit_side 960),
  `OrtConfig` threads 2, arena on, CPU-only, pool 1 — the same setup
  as the P2-042 golden test.
- Env-gated: without `PF_ENGINE_MODELS_DIR` the legs register
  nothing and `just bench` keeps working (the P2-035/P2-042 pattern).
- Both legs live in ONE bench function because ONNX Runtime allows
  only one environment per process — building the detector twice
  fails the second `OrtRuntime::new` (bench smoke run 1, 2026-12-07).

## Measured: text-det ms per tier (mean)

| tier | MP | textdet | ms / MP | pipeline (same run) | textdet share of detect |
| --- | --- | --- | --- | --- | --- |
| 512 | 0.262 | 62.7 ms | 239.2 | 644.2 ms | 8.9% |
| 1080p | 2.074 | 169.2 ms | 81.6 | 784.7 ms | 17.7% |
| 4K | 8.294 | 231.4 ms | 27.9 | 929.1 ms | 19.9% |

Text-det is 231.4 ms at 4K — 20% of the detect stages
(pipeline 929.1 ms + textdet 231.4 ms = 1160.5 ms), and the
template pipeline is still the dominant detect cost at every tier.

## Why the scaling is sublinear

31.6x pixels from 512 to 4K costs only 3.7x time (62.7 → 231.4 ms).
The detector downscales the longest side to `limit_side` 960 px
before inference (`scale_and_pad`, `textdet.rs`), so the ONNX run
is on a bounded-size tensor at every tier; the growth with MP is the
resize + postprocess (connected components, unclip at original
scale), not the inference. Do not extrapolate linearly from ms/MP.

## Batch scaling (text-det enabled)

| tier | 4x single (pipeline + textdet) | textdet_batch_4x | gain |
| --- | --- | --- | --- |
| 512 | 2827.6 ms | 2366.3 ms | 1.195x |
| 1080p | 3815.6 ms | 3042.7 ms | 1.254x |
| 4K | 4642.0 ms | 3493.5 ms | 1.329x |

Same-run comparison (the P2-039 shape). The gain is the thread
parallelism on a 1.5-CPU shared VM — modest but real, and consistent
with P2-039's template-only batch gain (1.225x / 1.285x / 1.258x;
same-run template-only re-measured here: 1.287x / 1.274x / 1.394x).
Per-image detection is inherently per-image work; nothing is shared
across images except the session pool.

## Budget math vs NFR-2 (image job p95 <= 30 s at <= 4K, 4 vCPU CPU-only)

Full 4K image-job stage sum on this machine (committed baselines):

| stage | 4K mean | share |
| --- | --- | --- |
| decode (png 4K) | 97.0 ms | 5.3% |
| template pipeline | 929.1 ms | 51.0% |
| text-det | 231.4 ms | 12.7% |
| inpaint (tiles proxy) | 222.7 ms | 12.2% |
| encode (jpeg q95 4K) | 343.4 ms | 18.8% |
| **sum** | **1823.6 ms ≈ 1.82 s** | **100%** |

**1.82 s vs the 30 s bar: ~16.5x margin — the detect stages use
6.1% of the budget.** The template pipeline is the biggest stage
(51%); text-det is 12.7%.

## Caveats (read before quoting the margin)

1. **Machine:** this VM is 1.5 shared CPUs; NFR-2 specifies a 4 vCPU
   worker. The direction favors the NFR-2 machine (more cores), but
   this is a mean-of-stages on a noisy shared VM, NOT a job p95.
   A p95 claim needs the real worker + the real job distribution.
2. **Inpaint is a proxy:** the 222.7 ms is the tiles bench, not the
   real LaMa ONNX runner (E2.5 / P2-045). If LaMa costs more, the sum
   moves — re-run this math when P2-045 lands.
3. **Not in the sum:** API/queue overhead, QC, storage I/O, and the
   job's own variance. The sum is the engine stages only.
4. **Clean fixtures:** worst-case full sweep/detect, no early exit —
   the numbers are the expensive end, not the typical end.

## Regression rule

Any `textdet/<tier>` mean >10% above the committed baseline = fix
ticket next run, S2 (the P2-024-PERF / P2-031 precedent). Compare with
`cargo bench -- --baseline main`.
