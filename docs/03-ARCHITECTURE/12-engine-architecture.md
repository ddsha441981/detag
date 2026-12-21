# Engine architecture — stage graph, extension points, performance, determinism

E2.8 ninth (P2-089). The removal engine is `crates/engine`: a pure
library that turns marked input bytes into cleaned output bytes plus a
quality report. It has no HTTP, no database, no queue — Phase 3 wires
it into jobs through the `Engine` trait. This doc is the map; the code
is the truth (`crates/engine/src/pipeline.rs` is the seam, `lib.rs`
is the module list).

## 1. Stage graph

```
input bytes
    │
    ▼
┌─────────┐  sniff · guards (size/dims/budget) · decode · EXIF/ICC/orientation
│ Intake  │  (P2-001–P2-010) — fail closed on unknown kind, oversize,
└────┬────┘  over-budget, 16-bit sources (8-bit pipeline; see §6)
     │
    ▼
┌─────────┐  template pack (NCC multi-scale + priors) ─┐
│ Detect  │  PP-OCRv5 DBNet text-det (env-gated model)  ├─► merge (NMS IoU 0.5)
└────┬────┘  EAST behind a flag (not shipped)           ─┘
     │        (P2-023–P2-044)
    ▼
┌─────────┐  regions → mask: rasterize, dilate 6 px default,
│  Plan   │  morphology, feather, tile plan
└────┬────┘  (P2-011–P2-022, P2-049)
    │
    ▼
┌─────────┐  LaMa ONNX (default off; needs a registered model file)
│ Inpaint │  or Telea pure-Rust fallback (default, no model file);
└────┬────┘  tiled for large masks, color-match post-pass, edge-aware
    │        composite bit-exact outside the mask
    │        (P2-045–P2-058)
    ▼
┌─────────┐  JPEG (quality ladder, 4:4:4) · PNG (lossless) ·
│ Encode  │  WebP/AVIF policies · ICC preserved · EXIF stripped ·
└────┬────┘  DPI/aspect kept · corrupted-output guard PF-4006
    │        (P2-059–P2-070)
    ▼
┌─────────┐  masked SSIM / PSNR vs the input complement ·
│   QC    │  gate (SSIM >= 0.98, PSNR >= 38 dB) · report JSON ·
└────┬────┘  one stronger retry on gate failure (wider dilation)
    │        (P2-071–P2-080, P2-077)
    ▼
{output bytes, mask, QualityReport}
```

`Engine::process` runs the whole graph. A gate failure is a
returned outcome (report verdict `Fail`), not an error — the caller
records `quality_failed` with the report attached. `Err` is for stage
failures (intake/detect/encode/guard): a corrupt output is never
delivered.

Modes (same engine, shorter graphs):

- `detect_only` (P2-082, FR-D-04): intake → detect → plan only.
  Returns the mask + detections, no output bytes, no pixel changes.
- `metadata_only` (P2-083, FR-D-09, NFR-43): byte-level EXIF/XMP
  strip; the compressed pixel payload is copied, never re-encoded,
  so stored pixels are bit-exact and C2PA is preserved. Accepts
  16-bit sources because it never touches pixels. TIFF/AVIF fail
  closed (no surgery path yet).
- Dry-run (P2-082): `process` with inpaint + encode skipped; the
  report is still produced.

## 2. Module map

| Stage | Modules (`crates/engine/src/`) | Notes |
| --- | --- | --- |
| Intake | `intake`, `hash`, `exif`, `icc`, `orientation`, `budget`, `guards`, `suite` | Magic-byte sniffing, decode matrix, hash/perceptual hash, decode memory budget (PF-2007) |
| Detect | `detect`, `template_pack`, `registry`, `textdet`, `overlay`, `detection_result`, `batch`, `calibration` | NCC matcher, pack versioning, DBNet + EAST, overlay-vs-scene classifier, batched inference |
| Mask ops | `region`, `rle`, `morphology`, `feather`, `nms`, `mask`, `mask_event`, `mask_suite`, `spaces`, `tiles`, `visualizer` | Region types, RLE codec, dilate/erode, feather, NMS/merge, tile planner, coordinate spaces |
| Inpaint | `inpaint`, `tile_engine`, `fallback`, `colormatch`, `composite`, `hires`, `memcap`, `ort_runtime` | LaMa runner, tile engine, Telea fallback, Lab color match, edge-aware composite, hi-res mode |
| Encode | `encode`, `metadata`, `exif` | Encode policy, JPEG/PNG/WebP/AVIF, ICC preservation, EXIF strip, DPI/aspect, naming/keys |
| QC | `metrics`, `thresholds`, `gate`, `report`, `retry`, `suite` | SSIM/PSNR (incl. complement + masked), single-source floors, gate evaluation, auto-retry, golden suite |
| Facade | `pipeline`, `cli`, `jobtemp`, `backend` | `Engine` trait + `DefaultEngine`, `pf-engine` CLI, per-job temp dirs, backend selection ADR |
| Support | `bin/golden.rs`, `benches/` | `pf-golden` regression runner, criterion benches per stage |

## 3. Extension points

The seams are traits, not flags — a new stage implementation plugs
in without touching the others:

- `Engine` (`pipeline.rs`): `process`, `detect_only`,
  `metadata_only`. This is the seam Phase 3 wires into jobs.
- Stage traits: `DetectStage`, `PlanStage`, `InpaintStage`,
  `EncodeStage`, `QcStage`. `DefaultEngine` wires the real stages;
  tests inject fakes through the same traits (the P2-081 precedent).
- Inpaint backends: `InpaintBackend::{Telea, Lama}`. Telea is the
  default (pure Rust, no model file, so the pipeline runs in CI);
  LaMa needs a registered model file and fails closed without it.
  Backend selection is an ADR + policy (P2-052), not a runtime
  guess: INT8 quantization was spiked and rejected (P2-056, NO-GO —
  SSIM 0.9714 < 0.98 floor; FP32 stays).
- Detectors: template pack (versioned, sha-pinned registry) and
  DBNet text-det are shipped; EAST lives behind a flag and is not
  shipped; YOLOv8n is a spike only — no training has been done and
  none starts without an approved GPU host (owner decision #11).
- Model registry: `registry.rs` pins models by sha256; a mismatched
  model fails closed. Model cards live in `docs/models.md`.
- Temp dirs: `jobtemp.rs` (`JobTempDir`, P2-088) gives each job its
  own `$root/detag-job-<uuid-v7>/`, cleaned on drop, with a boot
  sweep of orphans and a 10 GiB disk-budget guard. No production
  caller yet — the Phase 3 worker owns the root + boot sweep.

What is NOT an extension point: the quality floors. SSIM >= 0.98
and PSNR >= 38 dB live in one place (`thresholds.rs`, P2-072) and
change only by ADR. The gate re-checks the report's own verdict
instead of trusting it (P2-086 runner precedent).

## 4. Performance notes

All numbers below are measured on this VM (1.5 shared CPUs) unless
stated otherwise — NOT the NFR-2 4 vCPU worker. Treat them as
relative costs and regression tripwires, not production SLOs.
`just bench` / `just bench-check` (10% regression gate) is the
harness; benches live in `crates/engine/benches/`.

- Text detection (P2-043, `docs/eval/textdet-perf-p2-043.md`):
  DBNet 62.7 / 169.2 / 231.4 ms at 512 / 1080p / 4K; batch-4x gain
  1.195x / 1.254x / 1.329x. Full 4K stage sum ≈ 1.82 s against
  the NFR-2 30 s bar — about 16.5x margin on this VM.
- Inpainting (P2-053): single-pass LaMa ≈ 5.1–5.5 s; largest-tier
  tiled full-image ≈ 30.8 s. Tiling keeps the 1 GiB tile cap; the
  context pad is load-bearing (a fully-masked tile crop leaves no
  reference — see the inpainting guide).
- Encode (P2-067): per-format size ceilings jpeg 1.6x, png 1.2x,
  webp 10.0x; measured WebP 6.66–8.59x (the lossless cost,
  ADR-0124). Encode is the cheap stage; detection + inpaint
  dominate the budget.
- Memory: decode budget guard (PF-2007), 1 GiB tile cap, 10 GiB
  per-job temp budget (P2-088), memory caps as a first-class
  ticket (P2-054). The 6 GB dev VM is the constraint the caps
  are sized against; the NFR-60 worker is 4 vCPU / 8 GB.

## 5. Determinism statement

**Same input + params + model version twice = bit-identical
output** (FR-D-06). Proven end-to-end by
`crates/engine/tests/determinism.rs` (P2-051) and re-proven by
the golden suite on every run (`just golden`, 68/68 fixtures).

- The determinism params are input bytes + `EngineParams` +
  model versions (stamped in every report since P2-087, so a
  report names exactly what produced it).
- Thread count is NOT a determinism param: `PF_ENGINE_ORT_THREADS`
  1 / 2 / auto hash identical on the measured evidence
  (inpainting guide §6).
- What determinism does NOT promise: identical output across
  model versions, across a knob change (different params), or
  across backends (Telea ≠ LaMa by design). Those are different
  runs, recorded in the job.
- The per-job temp dir (P2-088) exists for this guarantee: a
  shared scratch dir is exactly how a stray file breaks
  bit-identical output.

## 6. Failure contract

- Fail closed, never silently degrade: unknown kind, oversize,
  over-budget, 16-bit source in `process`, mismatched model,
  disk-budget exceeded, corrupted output (PF-4006) — all errors,
  never a best-effort file.
- PF codes are the taxonomy (`crates/core/src/error.rs`): PF-2005
  pixel budget, PF-2007 decode budget, PF-4006 corrupted output,
  PF-2008 invalid hint (Phase 2.9). A stage failure names its
  stage (`EngineError::Intake / Detect / Plan / Inpaint /
  Encode / Qc`).
- Known limits (owner-decided, documented in README.md): the
  two-letter "AI" text-mark miss (P2-042 yardstick B + D,
  tight-box IoU >= 0.5, gate 31/32); DBNet returns the glyph
  core, not the full ascender-to-descender extent; LPIPS is an
  off-by-default secondary signal, never a gate (P2-074).
- Compliance: ownership attestation + AUP enforced; C2PA strip
  stays OFF behind the owner legal gate; SynthID removal is
  research-only with no claims.

## 7. Operator surface

- `pf-engine` CLI (P2-084, `crates/engine/src/cli.rs`): the
  engine end to end from a shell — `process`, `detect-only`,
  `metadata-only`, dry-run; exit codes 0/1/2 (P2-085 tests).
- `pf-golden` (P2-086): the 68-fixture regression runner;
  `just golden` / `just golden-json`; CI job `golden` (gated
  on the workflow files reaching GitHub, CI-WORKFLOWS-001).
- `pf-eval`: the detection eval pack (68 fixtures: 32 badge,
  32 text, 4 clean) — TP 32 / FP 6 / FN 0 at IoU >= 0.8,
  precision 0.8421, recall 1.0000.
- Knobs are `PF_` env vars only (no secrets; defaults in
  `.env.example`, runbook env table, `just env-check` +
  `just config-table-check`). The engine-relevant ones are
  listed in the inpainting guide's knob table.

## 8. Links

- System architecture (component diagram, crates/apps):
  `docs/03-ARCHITECTURE/01-system-architecture.md`
- Inpainting guide (pipeline, knobs, backend selection,
  determinism §6, memory): `docs/03-ARCHITECTURE/11-inpainting-guide.md`
- Format matrix (encode + metadata actuals):
  `docs/format-matrix.md`
- Metrics (SSIM/PSNR, gate, retry, LPIPS): `docs/metrics.md`
- Models (shipped / not shipped, registry pins):
  `docs/models.md`
- Eval notes: `docs/eval/textdet-perf-p2-043.md`,
  `docs/eval/int8-spike-p2-056.md`,
  `docs/eval/lpips-spike-p2-074.md`,
  `docs/eval/lpips-calibration-p2-079.md`
- Mask ops guide: `docs/03-ARCHITECTURE/08-mask-ops-guide.md`
- Template authoring + registry versioning:
  `docs/03-ARCHITECTURE/10-template-authoring-guide.md`,
  `docs/03-ARCHITECTURE/09-template-registry-versioning.md`
- Intake spec: `docs/03-ARCHITECTURE/07-intake-spec.md`
- Phase 2 ticket list: `docs/07-PHASES/PHASE-2-removal-engine.md`
  (E2.8 Engine facade + CLI, P2-081–P2-090)
