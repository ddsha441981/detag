# Detection-eval fixtures (P2-026)

Synthetic detection-eval pack: the committed `templates/prod/` pack's
8 templates composited over varied synthetic backgrounds at known
positions, with ground-truth boxes and a sha manifest. The synthetic
eval set P2-027 (calibration) and P2-030 (golden tests) consume.

## Contents

- 64 marked fixtures: 8 templates × 4 backgrounds × 2 placements,
  canvas 800×450, scale 1.0.
- 4 clean controls (one per background, no template) for the
  zero-false-positive leg.
- `manifest.json`: generator, `source: "synthesized"`, canvas, pack
  (`template-pack-prod-1`), and per-fixture template / kind /
  background / placement / ground-truth box / sha256 / bytes.

Backgrounds (all drawn by the generator — no photos, no scraped
assets): `flat-light` (solid 200), `flat-dark` (solid 60),
`gradient-h` (horizontal 40 → 220), `noise-blocks` (16 px cells,
seeded). Placements: `corner` (bottom-right, 8 px margin — exercises
the P2-025 position priors) and `centre`.

## Regenerating

```sh
just eval-fixtures-gen    # regenerate the pack in place
just eval-fixtures-check  # regenerate to temp, compare bytes + manifest
```

Determinism: fixed seeds, Pillow only. The generator loads the
COMMITTED prod pack PNGs and verifies each against
`templates/prod/manifest.json` (sha256 + bytes) before compositing —
a fixture pack built from a tampered pack is refused.

## Measured behaviour (P2-026 targeted proof, 2026-12-03)

The template matcher (P2-024 NCC) finds all 17 probed badge cases
(4 badges × 4 backgrounds at corner + 1 noise centre) at the exact
manifest box (IoU 1.0, raw scores 0.99–1.00), and all 4 clean
fixtures match nothing. All 32 text fixtures match NOTHING via
template NCC — thin-stroke text marks do not survive the matcher's
coarse scale; that is the known architecture (FR-D-02: the DBNet
text detector, P2-035, owns text marks), not a fixture defect. The
text fixtures await the DBNet path. See ADR-0090.

## What this is not

A precision/recall claim. The fixtures prove the matcher can find
the pack's own templates at known positions over known backgrounds;
real-image performance is P2-030's judgement, not this pack's.
