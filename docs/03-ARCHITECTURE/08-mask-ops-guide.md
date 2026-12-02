# Mask ops guide — spaces, RLE format, tuning knobs

> P2-022 (docs, Phase 2, E2.2 mask & region ops). Status: guide committed 2026-12-01.
> Source of truth for every claim below is the code it cites; where a
> number lives in code, the constant is named so a drift check can find it.
> The pieces this guide documents are P2-011–P2-021 (ADRs 0079–0086).
> No detector, hint, or inpainting exists yet — the ops below are parse-only
> library code today (the P2-003–P2-017 precedent); detectors land in E2.3,
> inpainting in E2.5, paste-back in P2-049.

## 1. Coordinate spaces (P2-017, ADR-0085)

The pipeline works in FOUR pixel spaces. They are Rust types
(`Pt<S>`, `Box2<S>` in `crates/engine/src/spaces.rs`), never comments:
passing a `Box2<Scaled>` where a `Box2<Decoded>` is expected is a compile
error, not a test failure. In JSON the space lives in the FIELD NAME
(e.g. `bbox_decoded`), never in a tag a reader could ignore. Rects are
half-open: `[x, x+width) x [y, y+height)`, `width`/`height >= 1`.
All space arithmetic is `u64` — a `u32::MAX` corner plus a scale must not
wrap.

```
stored file (EXIF orientation NOT yet applied)
        |
        |  P2-002 decode (stored dims)
        v
  +----------------+   Original — stored-file coordinates.
  |    Original    |   A rotated JPEG's stored dims. User hints
  +----------------+   arrive here (P2-090: a hint is drawn on the
        |              file as stored).
        |  P2-005 normalize_orientation (AppliedTransform)
        v
  +----------------+   Decoded — post-orientation pixels. THE
  |    Decoded     |   working space: detectors, regions, tiles,
  +----------------+   NMS, feather all operate here. For EXIF
     |          |      5-8 the decoded dims are the original dims
     |          |      SWAPPED — that swap is the single most
     |          |      likely off-by-scale bug, and it is why
     |          |      this space exists as a type.
     |          |
     | detector |      Scaled — a detector's working scale of
     | working  |      decoded space (FR-D-01 multi-scale
     | scale    |      template matching, P2-024). A match found
     v          |      at scale 1/2 has coords in Scaled, never
  +--------+    |      in Decoded. Mapping back needs the Scale
  | Scaled |    |      (exact rational `Scale { num, den }`, no
  +--------+    |      f32 anywhere, FR-D-06) and is CONSERVATIVE:
     |          |      origin floors, far edge ceils, so a converted
     |          |      box always covers AT LEAST the same pixels
     |          |      and never shrinks (a shrunk box could drop
     |          |      a watermark pixel out of the inpaint region).
     |          |      A decoded→scaled→decoded roundtrip therefore
     |          |      CONTAINS the original, and is exact when the
     |          |      scale divides evenly.
     |
     | P2-016 plan_tiles (tile edge <= 1024 px)
     v
  +--------+       Tile — tile-local coordinates inside one
  |  Tile  |       P2-016 `Tile`: origin at the tile's
  +--------+       decoded-space `(x, y)`. Inpainting (E2.5)
                   and paste-back (P2-049) work here.
```

Conversions are explicit methods, never silent. Original↔decoded needs
the `AppliedTransform` (P2-005) and the source dims — rects map by
mapping their two corners as POINTS and rebuilding, one source of truth;
the 90° family swaps dims; the inverse is exact. Decoded↔tile needs
the `Tile`: tile-local + origin = decoded; the exact `to_tile` FAILS
when the box is not fully inside the tile, and `clamp_to_tile` (the
P2-049 paste-back helper) clips visibly and returns `None` on no
overlap. Clamps are separate, named, `Option`-returning (`Pt::clamp_to`
lands on the edge, always succeeds; `Box2::clamp_to` is `None` when
fully outside) — a clamp at a call site is visible, never hidden inside
a conversion (the P2-016 no-silent-clamp precedent).

**The pin (ADR-0085 §2):** `BoundingBox` / `Point` / `Region` / `Tile` /
`TilePlan` all describe DECODED space. Original-space geometry enters
the pipeline ONLY through `Box2<Original>::to_decoded` (user hints).
The quality policy forbids resizing the pipeline image ("Resolution is
never changed"), so `Scaled` is a DETECTOR working scale only, never a
resized copy of the image.

Known gap (ADR-0085): the `Scaled` marker's scale factor is carried as
a method parameter, not in the type, so two different scales of
`Box2<Scaled>` are still confusable with each other — the caller must
not mix scales, and P2-024 owns that discipline.

## 2. Region types (P2-011, ADR-0079)

`RegionSet { schema_version, image_width, image_height, regions }`
(`crates/engine/src/region.rs`, `REGION_SCHEMA_VERSION = 1`). Empty
`regions` is valid (FR-D-04). A `Region` is `{ shape, kind, confidence,
source_model }`: `RegionKind` is template / text / hint; `confidence`
is finite in `0.0..=1.0`; an empty `source_model` is rejected.
`RegionShape` is internally tagged on `"type"`: box / polygon / RLE
mask. Coordinates are DECODED-space pixels, origin top-left.
Validation is fail-closed (`from_json` rejects a missing/unknown
version BEFORE deserializing; `deny_unknown_fields` everywhere):
boxes non-empty + inside with `u64` math, polygons >= 3 points inside,
RLE runs sum to the mask area, confidence finite in range.
`MAX_REGION_DIMENSION = 8000` per side, `MAX_REGION_PIXELS =
64_000_000` (64 MP) — the same caps bound the RLE codec below.
Known gaps: RLE bbox is the full mask rect (loose by design); polygon
self-intersection is NOT validated.

## 3. RLE format spec (P2-012, ADR-0080)

`crates/engine/src/rle.rs`: `encode_rle(mask, width, height)`,
`decode_rle(runs, width, height)`, `validate_runs(runs, width, height)`,
plus the `RegionShape` bridge `encode_rle_shape` / `decode_rle_shape`.
`RleError` is typed (`InvalidDims` / `LengthMismatch` / `InvalidRuns` /
`NotRleMask`), no panics.

**Wire format.** A mask is a flat row-major bit string of
`width * height` pixels (`false` = background, `true` = foreground),
encoded as alternating run lengths in a `Vec<u32>`:

- Runs alternate starting with BACKGROUND: `runs[0]` counts background
  pixels, `runs[1]` foreground, `runs[2]` background, and so on.
- **Leading-zero rule (ADR-0080 §2, the COCO-style exception):**
  `runs[0]` MAY be `0` when — and only when — the mask starts with a
  foreground pixel. Every run at index > 0 is `> 0`. The literal
  P2-011 convention ("every run > 0") is unimplementable as a total
  codec: a mask starting with foreground needs a leading zero run, so
  the literal rule makes `encode` partial on about half of all masks.
- Runs sum to exactly `width * height`.
- **Canonical form:** exactly one encoding per mask — decode-then-encode
  is the identity on runs, including the leading zero.

**Worked example.** A 4x2 mask, rows `00##` / `00##` (foreground on
the right): runs `[2, 2, 2, 2]` — 2 background, 2 foreground, 2
background, 2 foreground. (Runs continue across the row boundary; a
`[2,2,2,2]` that starts with foreground is `[0, 4, 2, 2]` — the leading
zero says "starts with foreground", then 4 foreground pixels.) The
all-foreground 4x2 mask is `[0, 8]`; the all-background mask is `[8]`.

**Size bounds (P2-006 caps, reused).** Dims 1..=8000 per side, at most
64 MP. `decode_rle` validates BEFORE allocating (dims, run count <=
area + 1 checked before the sum loop, so the loop is bounded by the
capped area; no zero runs past index 0; sum == area), so a hostile
encoding can never force an allocation it has not first proven;
`encode_rle` requires `mask.len() == width * height` exactly. A
`u32::MAX` run against a 4x2 mask is rejected by the sum check with no
allocation (unit-tested).

**Proof.** 1000-case deterministic property test
(`roundtrip_1000_random_cases`, seeded xorshift64 — `rand` is not a
workspace dep) + cargo-fuzz target `rle_codec` (P2-012: 6,564,153 runs
in 121 s, 0 crashes; re-proven P2-021: 5,836,021 runs in 121 s) +
`region_serde` fuzz target (P2-021: 2,936,828 runs in 121 s, 0 crashes).
Nightly runs both targets (`cargo +nightly fuzz run <target> --
-max_total_time=120`); crashes become issues with minimized inputs.

## 4. Tuning knobs (all in `detag_core::config`, validated at boot)

Every knob below is operator config (env var, `.env.example` +
runbook row + regenerated config table). Changing a default needs an
ADR + the golden suite green (quality policy §7). No new numbers are
chosen by this guide — each value is pinned by the ADR named.

| Knob (env var) | Default | Valid range / rule | What it does | Pinned by |
| --- | --- | --- | --- | --- |
| `PF_ENGINE_TILES_MAX` | 1024 | `>= 1` | Max tile EDGE in px (NOT a tile count — 1024 as a count would never bind: an 8000 px image needs at most 81 tiles at the 1024 edge). The tech-stack cap, "tiled <= 1024 px". | P2-016, ADR-0084 |
| `PF_TILE_OVERLAP_PX` | 64 | `< PF_ENGINE_TILES_MAX` | Tile overlap in px. Exactly twice the blend margin, so each abutting tile gets a full blend ramp. | P2-016, ADR-0084 |
| `PF_TILE_BLEND_MARGIN_PX` | 32 | `2 * margin <= overlap` | Blend margin in px — the cross-fade ramp P2-049 blends inside on tile edges. | P2-016, ADR-0084 |
| `PF_MORPH_DILATE_RADIUS` | 2 | `0..=64` (`MAX_MORPH_RADIUS`) | Morphology dilation radius, px — the metric-fairness band. | P2-013, ADR-0081 |
| `PF_MORPH_ERODE_RADIUS` | 1 | `0..=64` | Morphology erosion radius, px. | P2-013, ADR-0081 |
| `PF_MORPH_OPEN_RADIUS` | 1 | `0..=64` | Morphology opening radius, px. | P2-013, ADR-0081 |
| `PF_MORPH_CLOSE_RADIUS` | 1 | `0..=64` | Morphology closing radius, px. | P2-013, ADR-0081 |
| `PF_MASK_FEATHER_RADIUS` | 3 | `0..=64` (`MAX_FEATHER_RADIUS`) | Mask feather radius, px — the Gaussian transition band each side of the mask edge at paste-back (σ = radius/2; the 2%–98% band is ±radius). Radius 0 returns the hard alpha (exact 0.0/1.0, no blur call). | P2-014, ADR-0082 |
| `PF_NMS_IOU_THRESHOLD` | 0.5 | finite, `0.0..=1.0` | NMS / region-merge IoU threshold: two regions whose bbox IoU is `>=` this merge into one (user hints win precedence). Disjoint regions never merge even at threshold 0.0 (merge needs IoU `> 0.0`). | P2-015, ADR-0083 |

Related constants that are NOT knobs: `MAX_MASK_SNAPSHOT_BYTES =
131_072` (128 KiB, P2-018, ADR-0086 — serialized payload JSON cap for
one mask snapshot in job events; a dense 4000x300 text band is ≈6k RLE
runs ≈ 20–30 KB, so 128 KiB holds it with 4×+ headroom; a
pathological mask fails closed with `TooLarge`).

## 5. Op order — how the pieces compose

The pipeline order is fixed; each step consumes the previous step's
output, all in DECODED space:

1. **Detect (E2.3, not built yet)** produces raw regions.
2. **NMS + merge (P2-015, `nms.rs`)** — greedy, precedence-ordered
   (Hint 0 < Template 1 < Text 2), total order so deterministic per
   FR-D-06. Merges into the kept region with the HIGHEST IoU when IoU
   >= threshold AND > 0.0. The kept shape becomes the union bbox only
   when the loser sticks out; a contained loser leaves the winner
   byte-for-byte. Winner kind/confidence/source_model unchanged; every
   absorption appends a `MergeDecision` (merge logged).
3. **Tile plan (P2-016, `tiles.rs`)** — grid cover of merged bboxes
   with the tile edge / overlap / blend margin above; adversarial
   layouts tested (corner masks, huge masks).
4. **Morphology (P2-013, `morphology.rs`)** — imageproc LInf
   dilate/erode/open/close on RLE masks (`morphology::{dilate, erode,
   open, close}`, binary, foreground = non-zero). `prepare_mask`
   (P2-014) runs open THEN close (remove 1 px specks first, then fill
   1 px pinholes — standard denoise order), then feathers.
5. **Feather + blend (P2-014, `feather.rs`)** — binary mask →
   `Luma<f32>` → `gaussian_blur_f32` with σ = radius/2; blend is the
   convex combination `out = round(α·new + (1−α)·orig)` per channel,
   so every output channel lies inside `[min(orig,new),
   max(orig,new)]` by construction — that IS the halo guarantee: no
   overshoot, no ringing. Outside the dilated band the output equals
   the original EXACTLY (α = 0 beyond `ceil(radius)` px from any
   foreground pixel).
6. **Snapshot (P2-018, `mask_event.rs`)** — job events carry RLE mask
   snapshots per stage (`detect` = raw detector output before the
   P2-015 merge; `detect_refine` = the post-merge refined mask, the
   mask the pipeline actually inpaints — a snapshot point INSIDE the
   detect stage, NOT a pipeline stage). Payload:
   `{"event": "mask_snapshot", "stage": ..., "space": "decoded",
   "mask": {…RegionSet…}}`, capped at 128 KiB. For UI + debug only.
7. **Dev triage (P2-020, `visualizer.rs` + `pf-visualize` bin)** —
   overlay of masks on images (box → 1 px outline, polygon →
   Bresenham closed outline, RLE mask → per-pixel 50/50 tint;
   deterministic colour per `RegionKind`: template red, text green,
   hint blue). Dev-only tool, NOT the Phase 2 exit gate.

**Invariants re-proven by the mask suite (P2-019):** RLE roundtrip;
morphology idempotence bounds; feather invariant (outside-mask
untouched); tile coverage completeness.

## 6. Calibration

- **Metric floors** (SSIM >= 0.98, PSNR >= 38 dB, PNG untouched pixels
  bit-exact, VMAF >= 93) live in `docs/05-QUALITY/02-quality-benchmarks.md`
  and mirror the quality policy; the single source for CI thresholds is
  `crates/engine/src/metrics/thresholds.rs`. SSIM/PSNR are computed on
  the mask complement (mask dilated by policy radius for fairness).
- **Calibration procedure** (same file, §"Calibration procedure"): run
  the golden suite with current thresholds (target >= 90% first-try);
  verify floors sit above p10 of passing jobs by margin (>= 0.02 SSIM,
  >= 3 dB PSNR, >= 5 VMAF); if a floor fails the margin test, an ADR
  proposes the adjustment — owner-visible. **Threshold movement requires
  ADR + calibration rerun. No exceptions.**
- **Detector confidence calibration is P2-027** (E2.3, not built yet):
  score → calibrated confidence (logistic fit on a synthetic eval set);
  threshold policy; reports include raw + calibrated. Until P2-027
  lands, no calibrated-confidence number exists to tune — do not invent
  one from the NMS IoU threshold above (0.5 is a merge threshold, not a
  detection threshold).
- **Tuning a knob?** Change the env var, re-run the golden suite +
  `just bench` before/after, and record the ADR. A knob change that
  moves a metric floor needs the calibration rerun above.

## 7. Security + compliance notes

- Masks are derived from the user's own images inside the ownership
  boundary (AUP enforced). Nothing in this guide authorizes removing a
  watermark the user does not own the rights to.
- Provenance-strip stays OFF (`PF_FEATURE_PROVENANCE_STRIP`) until the
  owner signs the legal-review gate; no invisible-watermark removal
  claims are made anywhere in the mask ops.
- RLE decode validates before allocating (see §3) — a hostile mask
  encoding cannot force an unbounded allocation. Region JSON is
  fail-closed on unknown versions/fields. Snapshot payloads are capped
  at 128 KiB so one adversarial mask cannot bloat a job event.
- No secrets in this guide or in the mask code paths (PF_ env only).
