# Manual mode guide — hints for the removal engine

P2-096 (ADR-0157). What manual mode is, when to use it, the exact
contract the engine enforces, what it does to quality, and the
screenshot flow the Phase 4 console must implement. Every behaviour
below is already in the code (`crates/engine/src/hints.rs`,
`crates/engine/src/merge.rs`) or the API spec
(`docs/03-ARCHITECTURE/03-api-spec.md`, Hints section) — this guide
explains it, it does not invent a new one.

## 1. What manual mode is

A job's `mode` decides how the removal set is built:

| Job `mode` | Engine `MergeMode` | Removal set |
|---|---|---|
| `auto` | `Auto` | detections only |
| `manual` | `Union` | hints + detections, hints precedence (FR-D-03) |
| `detect_only` | same merge as the job mode | mask + detections, no pixels changed (dry-run parity, ADR-0144) |
| `metadata_only` | — | never touches regions; hints are rejected |

The mapping is the point most people get wrong, so state it plainly:
API `manual` maps to engine `Union`, **not** to engine `Manual`
(ADR-0153 §2). FR-D-03 says manual mode merges hints with automatic
detections, and the api-spec already promised exactly that. The engine
also has a hints-only `Manual` mode, but no API mode maps to it yet —
it exists for a future strict-hints option. If you send `manual`,
detections still run and still count.

Two merges happen, not one (ADR-0153 §3), because they answer
different questions and carry different dilations:

- **Mask level:** the detection mask (Plan stage, inpaint band
  `dilate_px` 6) OR the hint mask (`hints_to_mask`, policy radius
  2 px, ADR-0081). Growing hints by the 6 px inpaint band would
  violate ADR-0152 §2.
- **Region level:** hint regions + detections through
  `merge_regions`, whose precedence already puts `Hint` first. The
  winner kind and the decisions are where precedence is observable.

In both merges the result is a **union**, so precedence never drops a
pixel — it shows in the region list and the decisions, never by
erasing a hint or a detection from the mask.

## 2. When to use it — and when not to

**Use manual mode when:**

- **Auto missed a watermark (or part of one).** The detector did not
  flag it — a faint, small, or unusual mark, or a watermark the
  detector was never trained to recognise. Draw a hint over the miss
  and the union covers it.
- **You want a specific region removed that the detector did not
  flag.** Same mechanism: the hint adds a region the detector missed.
- **You want to check the mask before committing.** Run
  `detect_only` first (P2-095): it returns the merged mask +
  detections with no pixels changed, so you can see exactly what a
  manual run would remove.

**Do not use manual mode to:**

- **Shrink or undo a detection.** Union is OR — hints add regions,
  they never remove one. A false-positive detection stays in the
  removal set even if you draw no hint near it. If auto over-detects,
  manual mode cannot fix that; say so instead of drawing hints
  around the problem and hoping.
- **Fix a wrong detection.** Same reason: the wrong region is still
  inpainted. Adding hints only grows the set.
- **Send hints with `auto` or `metadata_only`.** Both are rejected
  fail-closed (`hints_not_allowed_for_mode`, §4) — hints are silently
  dropped nowhere in this system (the P2-017 no-silent-clamp rule).

## 3. The hint contract

A hint is one of two shapes, in the `POST /v1/jobs` body as `hints[]`
(P2-090, FR-D-03 / FR-J-01):

```json
{ "type": "box", "coords": [10, 20, 120, 40], "label": "logo" }
{ "type": "polygon", "coords": [[10, 20], [130, 20], [130, 60], [10, 60]] }
```

| Rule | Value |
|---|---|
| `box` coords | exactly `[x, y, width, height]` in pixels; `width` / `height` `>= 1`; `x + width <= image_width`, `y + height <= image_height` |
| `polygon` coords | `[[x, y], ...]`, at least 3 points; every point inside the image; no duplicated closing point |
| `label` | optional, at most 128 chars; a UI annotation only, never affects the mask |
| Cap | at most 50 hints per request; an empty list is valid (manual mode with no hints is an empty mask) |
| Unknown `type` | a serde failure → 422 `PF-2002` on the malformed-body path, not a PF-2008 |

**Coordinates are in ORIGINAL (stored-file) dims.** Hints are
validated against the original dims and converted to the decoded-space
mask with the EXIF orientation transform before rasterizing (P2-091,
`hints_to_mask`); a hint the transform cannot place fails closed.
The mask is then dilated by the policy radius (2 px, ADR-0081); an
empty list is an empty mask. Anything that sends preview or
display-space coordinates without converting them back is wrong by
construction — see §6 for what the console must do.

**Check order at job creation** (ADR-0154 §3): mode rejections
first (no DB — a request invalid on its face is rejected before quota
or attestation are consulted), then dims validation against the
upload's stored dims (before the quota pre-check, so an invalid
request never spends quota), then quota, then attestation. An upload
with no probed dims yet skips the bounds check — the engine still
validates at prepare time, so a skip is never a silent accept.

## 4. Errors — what the user sees

Any hint violation is **400 `PF-2008`** (`invalid_hints`) with
`field_errors` (P2-093) — the one 400 that carries them, so the web
console can highlight the exact field instead of a bare "invalid
hints". One entry per failed field, in request order; the first
failure wins (`validate_hints` stops at it, so a body never reports
two). Messages are generic (they never echo the offending value).

```json
{ "type": "https://docs.pureframe.dev/errors/PF-2008", "title": "invalid_hints",
  "status": 400, "code": "PF-2008", "detail": "the mask hints are invalid",
  "field_errors": [{ "field": "hints[0].coords", "code": "box_out_of_bounds",
    "message": "box must lie inside the image" }] }
```

| Field | Code | When |
|---|---|---|
| `hints` | `too_many_hints` | more than 50 hints in one request |
| `hints` | `hints_not_allowed_for_mode` | hints sent with `mode` `auto` or `metadata_only` |
| `hints[i].coords` | `box_empty` | a box with zero width or height |
| `hints[i].coords` | `box_out_of_bounds` | a box past the stored image edge |
| `hints[i].coords` | `polygon_too_few_points` | a polygon with fewer than 3 points |
| `hints[i].coords[j]` | `point_out_of_bounds` | polygon point `j` outside the image |
| `hints[i].label` | `label_too_long` | label over 128 chars |

Inside the engine, a hint failure maps to `EngineError::Plan` — the
user-facing 400 path lives at job creation, which validates first.
`Auto` + non-empty hints is `MergeError::HintsInAutoMode` at the
engine layer (defense in depth behind the API rejection).

## 5. Expected quality behavior

- **Outside the mask, pixels are bit-exact.** Every inpaint path
  composites bit-exact outside the mask (P2-048). Manual mode
  changes *which* pixels are in the mask; it never touches a pixel
  outside it.
- **Hints too small → residue remains.** The watermark is still
  visible where no hint covered it, and a re-scan (`detect_only`)
  will still detect it there. Fix by widening the hint, not by
  re-running the same hints.
- **Hints too big → clean pixels get inpainted.** The quality gates
  (SSIM ≥ 0.98, PSNR ≥ 38 dB on the mask complement, P2-071–P2-073)
  measure the *unmasked* region, so over-hinting costs quality
  score on pixels the user never asked to remove. Draw tight hints;
  the 2 px policy dilation is already the edge margin.
- **The gates apply the same to manual jobs.** A manual job is
  scored exactly like an auto job — the gates do not care how the
  mask was made.
- **Retry never widens your hints.** A retry re-plans the
  *detection* mask with the wider dilation and re-merges the FIXED
  hint mask (ADR-0153 §4). The hint radius is policy, never
  re-dilated on retry — widening it would eat user pixels the user
  never asked to remove.
- **Preview before you commit.** `detect_only` with the same hints
  shows the merged mask + detections with no inpaint stage (P2-095).
  Check the mask there; if it misses watermark or covers clean
  image, adjust the hints and preview again — a preview costs one
  image-job unit, a bad full run costs the same and leaves you
  re-running anyway.

## 6. Screenshot flow for Phase 4 — the console contract

> **Not built yet.** Phase 4 (Console & Admin) is 0/102, not started.
> This section is the contract the console must implement, not a
> description of existing UI. Anything in this section that the
> console does differently is a console bug, not a guide update.

1. **Open the image.** The user opens an uploaded image in the
   console. The console renders a preview (the "screenshot" the user
   annotates) — it may be downscaled for display.
2. **Draw hints on the preview.** The user draws boxes and polygons
   over the watermark on the preview image.
3. **Map preview coordinates back to original dims.** This is the
   step that decides whether hints work at all: the console must
   convert every drawn point from preview space to ORIGINAL
   stored-file dims, accounting for the preview scale *and* the
   EXIF orientation. The engine validates against original dims and
   applies the EXIF transform itself (§3) — so the console must send
   original-file coordinates, never preview coordinates. A console
   that sends preview-space numbers will fail bounds validation on
   any image whose preview is scaled or rotated, and the failure
   will look like a user error when it is a console bug.
4. **Submit with the job.** Hints travel in the `POST /v1/jobs`
   body with `mode: "manual"` (Union). Hints with `auto` or
   `metadata_only` are rejected — the console must not offer a
   hint-drawing UI on those modes.
5. **Surface PF-2008 field errors in place.** A 400 `PF-2008`
   carries `field_errors` naming the exact hint and field (§4) —
   the console highlights that field on the preview instead of
   showing a generic error. A body that fails validation never
   spends quota, so the user can fix and resubmit freely.
6. **Offer the `detect_only` preview.** Before the full run, the
   console offers a preview run: merged mask + detections, no
   pixels changed. Show the mask overlaid on the preview so the
   user can see residue (mask too small) or over-coverage (mask too
   big) before committing.
7. **Show the result with its mask.** The result view shows the
   output image with the mask overlay available, so the user can
   tell whether residue is a miss (adjust hints, re-run) or a
   detection the hints could not have removed (§2).

## 7. Pointers

- API contract: `docs/03-ARCHITECTURE/03-api-spec.md`, Hints section
  (`POST /v1/jobs` body, `hints[]`).
- Engine: `crates/engine/src/hints.rs` (`Hint`, `validate_hints`,
  `hints_to_mask`) + `crates/engine/src/merge.rs` (`MergeMode`,
  `merge_regions_for_mode`, `merge_masks`).
- Decisions: ADR-0153 (merge modes + API mapping), ADR-0154 (PF-2008
  field errors + check order), ADR-0155 (hint suite), ADR-0156
  (`detect_only` wiring), ADR-0144 (dry-run), ADR-0152 (coordinate
  spaces + EXIF transform), ADR-0081 (2 px policy dilation).
- Proof: `crates/engine/tests/hint_suite.rs` (7 tests, public API
  only) + `apps/api/tests/hint_validation.rs` (8 tests).
