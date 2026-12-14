# Engine benches

Criterion benches for the engine pipeline (P0-097), per resolution
tier (512², 1080p, 4K). Run: `just bench`.

## What is benched

| Bench file | Measures today |
| --- | --- |
| `detect.rs` | Detect prologue: decode tier fixture + resize to the 512-wide match scale; template-pack load + sha256-verify. NCC matcher per tier (`matcher/<tier>`, P2-024) + NCC + prior pipeline per tier (`pipeline/<tier>`, P2-031, the production call shape: `match_pack_with_priors`, top_k 4, default priors) + batched inference per tier (`batch_4x/<tier>`, P2-039: one `detect_batch` call over 4 copies of the tier fixture, matcher-only — the gain over 4x the sequential pipeline leg is the thread parallelism, ADR-0102 §2) + DBNet text-det per tier (`textdet/<tier>`, P2-043: `detect_boxes` on the tier fixture) + batched inference with the text detector (`textdet_batch_4x/<tier>`, P2-043: one `detect_batch` call over 4 copies with the pack + `Some(detector)`); the textdet legs are env-gated on `PF_ENGINE_MODELS_DIR` (no model = no benches registered) and share one bench function because ONNX Runtime allows only one environment per process. |
| `inpaint.rs` | Real LaMa pass (P2-053): whole-image single-pass per tier (`single/<tier>`, the full-image 1080p/4K times) + one-tile inpaint per tile size (`tile/<256\|512\|1024>`, tiles/s by tile size) + full production tiled run per tier at the default 512 tile (`tiled/<tier>`); peak RSS (VmHWM) printed per leg. Env-gated on `PF_ENGINE_MODELS_DIR` (no model = no legs registered); sample size 10 (one pass is ~5-7 s). |
| `encode.rs` | Real format-preserving encode paths per tier (P2-067): `jpeg/<tier>` (`encode_jpeg` ladder + 4:4:4), `png/<tier>` (`encode_png` lossless Best + untouched-pixel proof), `webp/<tier>` (`encode_webp` lossless VP8L). Each leg prints a `SIZE_RATIO` line and asserts a per-format output/input ceiling (no bloat). AVIF has no leg (opt-in `avif` feature, ADR-0124 probe timings). |
| `full_job.rs` | Chained stages per tier (decode → blur tiles → JPEG) + video input prep (load 1080p fixture + sha256). |
| `decode.rs` | Decode per tier per format (png/jpeg/webp clean fixtures) through the engine's `decode_image` (P2-002) — the intake decode path, sniffed kind forced — plus the `decode_budgeted` group (P2-007), same tiers/formats through the budgeted path. |

## Scaffold status — read before quoting numbers

The engine is a Phase 2 placeholder, so these benches measure the
pipeline's **scaffold operations**, not the product stages:

- **Detect:** the NCC template-match kernel IS benched per tier (`matcher/<tier>`, P2-024, 4K < 2 s AC) and the shipped NCC + prior pipeline IS benched per tier (`pipeline/<tier>`, P2-031, production call shape). The batched call IS benched per tier (`batch_4x/<tier>`, P2-039, 4 images per call). The DBNet text-det cost IS benched per tier (`textdet/<tier>`, P2-043, 4K 231.4 ms) + the batch leg with the text detector enabled (`textdet_batch_4x/<tier>`, P2-043, 4K 3493.5 ms vs 4x single 4642.0 ms = 1.329x); both textdet legs are env-gated on `PF_ENGINE_MODELS_DIR` (no model = no benches registered, `just bench` keeps working) and share one bench function because ONNX Runtime allows only one environment per process. The prologue bench measures the steps the real matcher keeps.
- **Inpaint:** the REAL LaMa pass is benched per tier (`single/<tier>`, P2-053, whole-image single-pass) + per tile size (`tile/<256|512|1024>`, tiles/s) + the full production tiled run per tier (`tiled/<tier>`, default 512 tile); peak RSS (VmHWM) is printed per leg and recorded in ADR-0115. The P0-097 blur proxy is gone.
- **Encode:** the REAL engine encode paths are benched per tier
  (P2-067: jpeg/png/webp, replacing the P0-097 `image`-crate
  scaffold), with a size-ratio ceiling asserted per leg.
- **Full job:** the chained shape is real; each stage's body is
  replaced by its Phase 2 implementation. The video processing
  factor (vs realtime) is NOT measured here — it needs the real
  video pipeline.

## Baselines

`just bench` saves a `main` baseline per bench (criterion's own
storage under `target/criterion/`, gitignored). The committed
baselines live in `baselines/` as one `estimates.json` summary per
bench, copied there by `just bench` via `scripts/bench_baseline.py`
after the run — a committed baseline is the record the next run
compares against, so it is committed with the code that produced it
like any other generated artifact. The script only copies the
estimate summaries (mean/median), never raw samples.

## Running

```sh
just bench            # fast defaults: 10 samples, 3 s measurement per bench
cargo bench -p detag-engine -- --sample-size 100 --measurement-time 10   # full run
cargo bench -p detag-engine --bench detect   # one stage
```

## Regression rule (benchmarks doc)

Regression > 10% on any benchmark without an ADR = fix ticket next
run. Compare with `cargo bench -- --baseline main` (criterion
compares against the saved `main` baseline), or run the gate
(P2-067): after a bench run and BEFORE `bench_baseline.py`
overwrites the committed numbers, `just bench-check` compares the
fresh estimates against `baselines/*.json` and fails on any
>10% mean regression. It is deliberately not wired into
`just bench`: the committed baselines are measured on the dev VM
and CI-runner speed vs VM speed is unproven, so auto-failing the
nightly on cross-machine noise would be a guessed gate.
