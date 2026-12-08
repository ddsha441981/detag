# Model cards — Detag engine models (P2-044/P2-045, ADR-0097/0098/0099/0104/0105/0107)

One card per model the engine knows about: what it is, where it comes
from, what it costs, and what it cannot do. Capabilities are stated
plainly — a model that is not shipped, not pinned, or not trained says
so on its card instead of being left out.

The registry is the source of truth for shipped models:
`models/registry.json` (format v1, P2-034) lists each required model as
`{model_id, file, sha256, license, source_url}` — all five fields
required. At boot `ensure_models` verifies every registered file on
disk by streaming sha256 (P0-084); a missing file is downloaded from
its `source_url` and verified before it is moved into place; a corrupt
file refuses start with a typed `ShaMismatch` plus a structured alert
— corrupt is NEVER silently re-downloaded. A missing manifest is an
empty registry (healthy-empty). One download may write at most 1 GiB.
The model files themselves are NOT committed — they download at boot;
the local copy used by tests lives at `.scratch/p2-035/`.

Status legend: **SHIPPED** = registered in `models/registry.json`,
pinned, probed, and used in production. **NOT SHIPPED** = the engine
knows the name (flag / spike / plan) but no model file is registered
or runs. **PLANNED** = the kit names it for a later ticket; nothing
is pinned yet.

Note on names: the quality policy's report strings
`"detector": "dbnet-det-v2"` and `"inpainter": "lama-fp16-v1"` are
report labels, NOT model ids (ADR-0098). The model ids below are the
honest artifact names.

Logo detection in v1 is NCC template matching (ADR-0005), not a
model — so it has no card here. The YOLO card below covers the
spike that measured the heuristics' headroom.

---

## pp-ocrv5-mobile-det — SHIPPED (the text detector)

| Field | Value |
| --- | --- |
| model_id | `pp-ocrv5-mobile-det` |
| File | `PP-OCRv5_mobile_det_infer.onnx` |
| sha256 (pinned) | `d7fe3ea74652890722c0f4d02458b7261d9f5ae6c92904d05707c9eb155c7924` |
| License | `Apache-2.0` |
| Source | `https://huggingface.co/msbayindir/rag-chunker-models/resolve/main/PP-OCRv5_mobile_det_infer.onnx` |
| Size | 4,748,769 bytes |
| Registered | Yes — one of two entries in `models/registry.json` (v1) |

**What it is.** PaddleOCR PP-OCRv5 mobile text detector (DBNet,
mobile backbone) — an unmodified PaddleOCR export from the Hugging
Face mirror `msbayindir/rag-chunker-models`. The sha above was
measured from the real artifact on 2026-12-05 and cross-checked
against the checksum published on the model card (ADR-0098). The
83.7 MB server variant was rejected — 18x the bytes for small-text
recall this ticket does not need. The kit names no concrete model;
this card is the choice P2-035 made and measured.

**Shapes.** Input `x`, f32 NCHW, fully dynamic `[-1, 3, -1, -1]`.
Output `fetch_name_0`, f32 `[-1, 1, -1, -1]` — the probability map
at FULL input resolution for this export (no 4x upsample; output
H/W == input H/W). Preprocess: scale the RGB image so the max side
is `<= limit_side` (never upscale), zero-pad H/W up to a multiple of
32 (padding, not rounding down — rounding down would crop content),
ImageNet normalize (mean `[0.485, 0.456, 0.406]`, std `[0.229,
0.224, 0.225]`), NCHW f32.

**Thresholds (all in core config, `.env.example` + runbook + config
table).**

| Setting | Default | Range | Meaning |
| --- | --- | --- | --- |
| `PF_ENGINE_TEXTDET_BIN_THRESH` | 0.3 | 0.0–1.0 | Binarize threshold on the probability map (`det_db_thresh`) |
| `PF_ENGINE_TEXTDET_BOX_THRESH` | 0.5 | 0.0–1.0 | Per-box score floor (`det_db_box_thresh`) |
| `PF_ENGINE_TEXTDET_UNCLIP_RATIO` | 2.0 | 1.0–10.0 | Unclip ratio (`det_db_unclip_ratio`) |
| `PF_ENGINE_TEXTDET_LIMIT_SIDE` | 960 | 32–4096 | Max input side in px (`limit_side_len`) |
| `PF_ENGINE_TEXTDET` | `dbnet` | `dbnet` \| `east` | Detector kind (fail-closed on anything else) |

Post-processing (v1 = BOXES, not polygons — a cv2-style polygon
unclip is deferred, ADR-0098): binarize at `bin_thresh`; connected
components by union-find over the binarized map; per-component
axis-aligned bbox; score = mean probability inside the bbox; drop
components scoring below `box_thresh`; unclip = expand the box
around its center by linear factor `sqrt(unclip_ratio)` (the box
approximation of PaddleOCR's area-based unclip, which grows area by
`unclip_ratio`); clamp to the image; rescale to original-image
coordinates. Boxes become `Region { shape: Box, kind: Text,
confidence: score, source_model: "pp-ocrv5-mobile-det" }`.

**Where it runs.** `DbNetDetector` in `crates/engine/src/textdet.rs`
(`OrtRuntime` + `TextDetConfig`); the default detector
(`PF_ENGINE_TEXTDET=dbnet`); wired into the pipeline via
`build_text_detector` and `detect_batch`. `models_health()` verifies
it for `/readyz` (the API's default `./models` usually has no
manifest and reports healthy-empty — the worker boot, which refuses
start on a corrupt/missing model, remains the enforcement point).

**Measured (P2-042/P2-043, this VM — 1.5 shared CPUs, not the NFR-2
4 vCPU worker).** Text-det per tier: 62.7 ms (512) / 169.2 ms
(1080p) / 231.4 ms (4K); batch 4x vs 4x single: 1.195x / 1.254x /
1.329x. Full 4K image-job stage sum ≈ 1.82 s vs the NFR-2 30 s p95
bar (~16.5x margin; inpaint is a tiles proxy — single-tile cost
now measured in the LaMa card, 7.6–9.7 s per 512 tile on this VM;
the full-job re-run waits for P2-046 tiles). Golden gate (P2-042): tight-box IoU `>= 0.5`, 31/32 text
fixtures, min non-miss tight IoU 0.5394. `just eval` baseline
unchanged: TP 32 / FP 6 / FN 0.

**Known limits.**

- Returns the glyph core: the detector's box is the x-height band
  widened by the unclip, so tight-box IoU straddles the 0.5 bar by
  geometry, not by quality (26/32 pass 0.6, 5 near-miss at 0.54–0.57).
- The 2-letter `AI` mark on the busy noise-blocks background at
  corner placement (`text-ai-noise-blocks-corner.png`) is a genuine
  miss — the detector returns only a 3x2 speck; the centre twin
  detects fine at 0.72. Documented known limit; the gate runs on
  31/32 (ADR-0105, owner decision B + D; README.md Known
  limitations).
- Boxes, not polygons: rotated text is flattened to an axis-aligned
  box; orientation is lost.
- The manifest box is the template placement box (transparent
  padding included) — a perfect detector scores only ~0.34 against
  it, so the gate is measured against the tight glyph box instead.
- 6 known text cross-template false positives from the ADR-0092
  baseline are expected to shrink once textdet is wired into the
  pipeline — not re-baselined in P2-035.
- `model_version` reports `i64::MAX` (unset in the file — log-only,
  not fatal).

**Capabilities, plainly.** Detects text marks on the 32-fixture set
at the 0.5 tight-box gate. Does NOT detect logos (that is NCC
template matching). Does NOT inpaint.

---

## east-text-detection — NOT SHIPPED (flag exists, no model pinned)

| Field | Value |
| --- | --- |
| model_id | `east-text-detection` |
| File | — (none registered) |
| sha256 (pinned) | — (none exists to pin) |
| License | — (none recorded) |
| Source | — (see below) |
| Registered | **No** — no EAST entry in `models/registry.json` |

**What it is.** EAST (Zhou et al. 2017), the TF1 frozen graph
`frozen_east_text_detection.pb` (argman/EAST), distributed as a
Dropbox tarball linked from OpenCV's docs/samples. No published
sha256 exists for it (OpenCV's tutorial publishes a sha only for the
test image, not the model), and it is a `.pb`, not ONNX — the runtime
is ONNX-only (P2-033 `ort`).

**The only documented ONNX route is self-conversion with tf2onnx**
(NVIDIA Triton conceptual guide):

```text
python -m tf2onnx.convert --input frozen_east_text_detection.pb \
  --inputs "input_images:0" \
  --outputs "feature_fusion/Conv_7/Sigmoid:0","feature_fusion/concat_3:0" \
  --output detection.onnx
```

A self-converted artifact has no published sha to pin against and
needs a TensorFlow install; the conversion + measured pin + probe is
a follow-up ticket's work, NOT P2-036. No sha is invented. A Hugging
Face candidate was REJECTED: `StabRise/text_detector_onnx_v1.1` —
278 MB single `model.onnx`, nothing on the card ties it to EAST, no
published sha; not an EAST model, 62x the DBNet model. The OpenCV
Zoo has NO EAST ONNX.

**Shapes (from OpenCV's `samples/dnn/text_detection.cpp`
`decodeBoundingBoxes`, verified in ADR-0099).** Scores
`[1, 1, H/4, W/4]`, geometry `[1, 5, H/4, W/4]` (d0 top, d1 right,
d2 bottom, d3 left distances + angle), cell offset 4.0 px; the score
map is at 1/4 input resolution in each dim. Preprocess: scale so the
max side is `<= limit_side` (never upscale), zero-pad H/W up to a
multiple of 32, mean-subtract `(123.68, 116.78, 103.94)` + swapRB
(BGR), NCHW f32, no `/255` division (the OpenCV EAST convention).
Output names are PROVISIONAL (the tf2onnx conversion names
`feature_fusion/Conv_7/Sigmoid:0` for scores and
`feature_fusion/concat_3:0` for geometry) — re-probe when a converted
ONNX is pinned; a missing output is typed
`TextDetError::MissingOutput`.

**Thresholds.** `box_thresh` 0.5 (exactly OpenCV's EAST confidence
default — the shared `PF_ENGINE_TEXTDET_BOX_THRESH`); NMS by IoU at
`EAST_NMS_IOU = 0.4` (OpenCV's default; a constant, not a config
var). `bin_thresh` / `unclip_ratio` are DBNet-only; EAST ignores
them.

**Status.** `PF_ENGINE_TEXTDET=east` fails closed TODAY with typed
`TextDetError::ModelNotRegistered`: the factory resolves the kind's
model through the registry, and east has no entry. The `EastDetector`
implementation (pre/post unit-tested with tiny synthetic tensors)
exists behind the flag; no EAST model runs anywhere.

**Why dbnet is the default (ADR-0099).** (a) DBNet is the only
detector with a measured, pinned, probed model on this VM — an east
default would be a default that cannot boot. (b) EAST has no
verifiable ONNX pin at all. (c) DBNet is actively maintained
(PaddleOCR PP-OCRv5) while EAST is a 2017 TF1-era frozen graph. (d)
DBNet's probability map is at full input resolution, EAST's score
map at 1/4. (e) EAST's rotated output must be flattened to
axis-aligned boxes for the `Region` shape, losing orientation, while
DBNet's boxes are native.

**Known limits.** Orientation is lost (axis-aligned bbox of each
rotated rect). Score map at 1/4 resolution. Output names
provisional until a converted ONNX is pinned and re-probed.

**Capabilities, plainly.** There is no EAST model to run. The flag,
the trait implementation, and the pre/post math exist; the model
does not.

---

## yolov8n-logo-detector — NOT SHIPPED (spike only, no model trained)

| Field | Value |
| --- | --- |
| model_id | — (no model exists) |
| File | — (none) |
| sha256 (pinned) | — (none) |
| License | — (none) |
| Source | — (none) |
| Registered | **No** — no YOLO entry in `models/registry.json`, no YOLO code in the repo |

**What it is.** A spike (P2-041, ADR-0104), not a model. Verdict:
**NO-GO for v1, GO for Phase 6 research.** No trained model was
evaluated — there is no GPU and no ultralytics on this VM, and
nothing was trained — so the "eval clearly beats heuristics" bar
cannot be claimed for a model that does not exist. What the spike
measured is the heuristics' FAILURE on hard/novel cases: that is
headroom, not a model's win. v1 ships the NCC heuristics (ADR-0005).

**Dataset (the spike's durable output).** `scripts/logo_dataset_gen.py`
(GENERATOR_VERSION 1) renders 520 marked samples + 4 clean controls
(canvas 800x450): known leg 448 = 8 pack templates x 4 backgrounds x
2 placements x 7 variants (plain, rot15, rot30, scale06, scale14,
opacity05, occluded); novel leg 72 = 3 in-house styles
(seal-circular, ribbon-corner, watermark-faint) x 4 backgrounds x 2
placements x 3 variants (plain, rot15, opacity05). Manifest with sha
table + ground-truth boxes + variant params + `yolo_class` per
fixture; `--check` regenerate-and-compare mode. YOLO export at
`crates/engine/tests/fixtures/logo-dataset/yolo/`: `images/train/*.png`
are SYMLINKS to the dataset PNGs (one source of truth),
`labels/train/*.txt` carry one normalized-xywh line per fixture (6
decimals; clean fixtures get an EMPTY label file — the YOLO
background-image convention), `data.yaml` (`nc: 11`, names = 8 pack
templates in manifest order + 3 novel styles). `val` repeats the
train split on purpose: this is a spike export, not a train/val
split — a training ticket owns the split.

**Measured (template-pack-prod-1, shipped thresholds, top_k 4,
default priors; `docs/eval/logo-spike-p2-041.md`, regenerated by
`just eval-logo`).** Overall TP 58 / FP 12 / FN 462 — precision
0.8286, recall 0.1115, F1 0.1966. Known F1 0.2171 (TP 56 / FP 12 /
FN 392); novel F1 0.0541 (TP 2 / FP 0 / FN 70). known/plain TP 32 /
FP 6 / FN 32, F1 0.6275 — the 32 TP are exactly the 32 badge
fixtures (the `just eval` baseline reproduces: badge recall 32/32);
the 32 text fixtures score 0. Hard known legs: rot15 / rot30 /
scale06 / occluded recall 0.0000 (0/64 each); scale14 recall 0.0312
(2/64); opacity05 recall 0.3438 (22/64, F1 0.4783). Novel/plain
2/24 (recall 0.0833) — both TPs are `watermark-faint` (2/8, recall
0.25; seal-circular 0/8, ribbon-corner 0/8): the faint watermark
reuses the "AI GENERATED" wording, so a text template can NCC-match
its glyphs at IoU >= 0.8; the seal and ribbon have no matching
template and score zero. Clean fixtures: 0 FP.

**The bar for a future trained model.** Beat F1 0.1966 overall /
0.0541 novel on the same set. Before any ship decision it needs
three things: (a) a GPU host for training — owner-input-needed #11
(safe default: NO training until a host is approved); (b) a
real-logo validation set (this set proves the pipeline on synthetic
marks, not real logos — transfer needs real-logo validation); (c) a
trained-model eval that beats the spike numbers above. The ADR-0005
`>= 500` labeled-sample bar is now MET (520 labeled samples,
YOLO-exported, drift-checked by `just logo-dataset-check`), so a
Phase 6 training spike is unblocked on data.

**Capabilities, plainly.** There is no YOLO model to use. The
dataset waits in the repo; the training host, the real-logo
validation set, and the trained model do not exist yet.

---

## big-lama (LaMa inpainting) — SHIPPED (the inpainter, P2-045)

| Field | Value |
| --- | --- |
| model_id | `big-lama` |
| File | `lama_fp32.onnx` |
| sha256 (pinned) | `1faef5301d78db7dda502fe59966957ec4b79dd64e16f03ed96913c7a4eb68d6` |
| License | `Apache-2.0` |
| Source | `https://huggingface.co/Carve/LaMa-ONNX/resolve/main/lama_fp32.onnx` |
| Size | 208,044,816 bytes |
| Registered | Yes — one of two entries in `models/registry.json` (v1) |

**What it is.** LaMa (big-lama) — the `Carve/LaMa-ONNX`
`lama_fp32.onnx` export of advimman/lama, the canonical community
export, Apache-2.0. The sha above was measured from the real
artifact downloaded on 2026-12-08 (ADR-0107 §1). The alternative
`smile-forge/big-lama-onnx` (dynamic H/W) was rejected for the v1
pin — its Fourier units are rewritten as matrix products and the
repo is newer/less-vetted; it is the P2-046/P2-053 revisit candidate
if the 512-resize proves too lossy.

**Shapes.** Input `image`, f32 `[1, 3, 512, 512]`, RGB /255, and
`mask`, f32 `[1, 1, 512, 512]`, 1 = remove. Output `output`, f32
`[1, 3, 512, 512]`, RGB 0–255. FIXED 512x512 — the runner scales
the max side to 512 and black-pads the other side (P2-046's tile
engine owns the native-resolution path for large images). The
model reports no version (`i64::MAX` = unset, like PP-OCRv5), so
it contributes no `model_versions` entry. Preprocess: scale + pad
to 512, mask binarized at `>= 0.5`; postprocess: clip + round to
u8, crop the pad, resize back, composite — model pixels inside
the mask, original pixels outside (bit-exact outside by
construction).

**Thresholds (in core config, `.env.example` + runbook + config
table).**

| Setting | Default | Range | Meaning |
| --- | --- | --- | --- |
| `PF_ENGINE_INPAINT_FP16` | `false` | `true` \| `false` | Run the fp16 model (`big-lama-fp16`) instead of fp32 |

The fp16 artifact is a DIFFERENT file (`lama_fp16.onnx`, 106 MB)
— the flag selects its registry entry, it never converts fp32 at
runtime. No fp16 entry is pinned yet, so `true` fails closed with
`ModelNotRegistered` until a follow-up pins + measures it.

**Where it runs.** `LamaInpainter` in `crates/engine/src/inpaint.rs`
(`OrtRuntime` + `InpaintConfig`); built via `build_inpainter`
(registry lookup by model id, missing entry fails closed).
`models_health()` verifies it for `/readyz` like every registered
model. No production caller yet — the pipeline wires the inpainter
in Phase 3 (the parse-only precedent). The local copy used by
tests lives at `.scratch/p2-045/`.

**Measured (P2-045 probe + integration test, this VM — 1.5 shared
CPUs, not the NFR-2 4 vCPU worker).** Determinism: same input
twice → bit-identical, max abs diff 0.0 (FR-D-06). Inference
7.6–9.7 s per 512 image on this VM. Flat-gradient fixture
(40x20 mark): masked-region PSNR 39.97 dB in the Rust integration
test (probe: 40.97 dB — the 1 dB delta is rounding-convention
noise between the Python probe and the Rust runner, not a model
difference), masked SSIM 0.9841, mean abs err 2.16, max abs err 4
in the probe — the integration test gates this construction at
38 dB. Noisy-fixture masked PSNR 19.06/19.59 dB (measured, not
gated — exact noise is irreproducible, NOT a model failure).
`just eval` baseline unchanged: TP 32 / FP 6 / FN 0.

**Known limits.**

- Fixed 512x512 input: any other size is scaled + padded, so a
  4K image loses detail in one pass — P2-046 tiles it.
- Masked-region quality is only gated on flat/gradient
  backgrounds, where the 38 dB bar is honest and grounded; on
  noisy fixtures the masked PSNR is reported, not gated.
- The mask is binarized at `>= 0.5` after resize, so the
  model-input mask matches the composite mask to sub-pixel
  accuracy; the edge-aware composite in P2-049 owns seam
  behaviour.
- fp16 is flag-only: no fp16 model is pinned, and the flag fails
  closed until one is.

---

## Registry mechanics (for operators)

- Manifest: `models/registry.json`, `registry_version: 1`. Every
  entry needs all five fields (`model_id`, `file`, `sha256`,
  `license`, `source_url`); unknown fields are rejected (a typo
  tripwire); the file name must be a plain file name (no `/`, no
  `..`); the sha must be 64 lowercase hex chars.
- Boot: `ensure_models` (P2-034) verifies on-disk files by streaming
  sha256, downloads missing ones from `source_url` (1 GiB cap),
  verifies the download before moving it into place, and refuses
  start on any mismatch (`ShaMismatch` + structured `tracing::error!`
  alert naming the model and both hashes). A corrupt file is never
  silently re-downloaded — re-downloading would mask disk tampering.
- Health: `models_health()` backs the `/readyz` models component —
  every registered file must exist with a matching sha; a missing or
  corrupt entry is unhealthy.
- Models dir: `PF_ENGINE_MODELS_DIR` (default `./models`). The
  worker boot is the enforcement point; compose mounts the models
  volume only into the worker today.
