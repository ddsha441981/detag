# Redistribution compliance (P2-101, E2.10)

Statement of what Detag redistributes, what it does not, what
attribution it owes, and how to ask for a takedown. Source of truth
for the license audit is `docs/models.md` (the P2-097 audit table,
machine-enforced by `scripts/license_audit_check.py`); the registry
pins are `models/models.toml` + `models/registry.json` (P2-099).
Nothing in this file changes a pin — re-pinning goes through
governance (ADR + table + registry together, P2-099 policy).

## What is redistributed

### Pinned models (both Apache-2.0, redistribution allowed)

| Model | Version (pin) | sha256 | License | Source |
| --- | --- | --- | --- | --- |
| `big-lama` | `c3c0c9e468934d62e79c329e35d82dd09ff8c444` (Carve/LaMa-ONNX commit) | `1faef5301d78db7dda502fe59966957ec4b79dd64e16f03ed96913c7a4eb68d6` | Apache-2.0 | https://huggingface.co/Carve/LaMa-ONNX/resolve/main/lama_fp32.onnx |
| `pp-ocrv5-mobile-det` | `paddle3.0.0` | `d7fe3ea74652890722c0f4d02458b7261d9f5ae6c92904d05707c9eb155c7924` | Apache-2.0 | https://huggingface.co/msbayindir/rag-chunker-models/resolve/main/PP-OCRv5_mobile_det_infer.onnx |

Attribution for both lives in the repo-root `NOTICE` file (Apache
notice + © 2021 Samsung Research for LaMa; PaddlePaddle Authors for
PaddleOCR). The pp-ocrv5 mirror is unofficial; its sha was
cross-checked against the published checksum (ADR-0098).

### Synthesized in-house assets (own work, Apache-2.0)

| Asset | Generator | Ships? |
| --- | --- | --- |
| Template packs (dev + prod) | `scripts/templates_gen.py` | Yes (pack) |
| Eval fixture sets (golden / eval / logo-dataset / bombs) | `scripts/fixtures_gen.py`, `eval_fixtures_gen.py`, `logo_dataset_gen.py`, `gen_bomb_fixtures.py` | Yes (repo) |
| Metric vectors (ssim / psnr / validation) | `scripts/gen_ssim_vectors.py`, `gen_psnr_vectors.py` | Yes (repo) |
| `ort-identity-v1.onnx` (ORT test fixture) | Hand-built Identity fixture | Yes (repo) |

No scraped assets, no brand marks, no photos: fixture backgrounds
are drawn, fixture text is generic ("DETAG", "AI GENERATED"). The
governance rule is written down in the P2-102 ADR: only synthesized
templates + permissively licensed models, no scraped watermark assets
ever.

### Rust dependencies

Redistributed per-crate under their own licenses, gated by the
cargo-deny allow-list in `deny.toml` (CI `cargo-deny` job). Not
re-audited here.

## What is NOT redistributed

| Asset | Why not |
| --- | --- |
| `east-text-detection` | GPL-3.0 (copyleft). No model pinned; `PF_ENGINE_TEXTDET=east` fails closed with `ModelNotRegistered`. |
| `vgg16.tv_in1k` (LPIPS spike) | BSD-3-Clause code but weights trained on ImageNet (non-commercial research terms) — not cleared, scratch only (P2-074). Review required before any ship. |
| `lpips_lins.npz` (LPIPS spike) | Scratch only (P2-074). |
| `big-lama-int8` | NO-GO verdict (P2-056: SSIM 0.991 → 0.971, below the 0.98 floor, no speed gain). Scratch only; registry untouched. |
| DejaVu Sans / Liberation Sans (fixture fonts) | Generation-time only, read from the host system; font files are NOT in the repo. |

## Takedown contact

- **Contact (placeholder):** `abuse@detag.invalid` — a placeholder,
  not a working address. No abuse/legal/support email and no domain
  exist for Detag yet (owner-input-needed #13 in
  `docs/09-STATE/DECISIONS.md`); the real address replaces this
  placeholder before any public launch, and the status page (Phase 4)
  publishes it with the intake queue and the 72-hour response SLA
  required by `docs/02-REQUIREMENTS/05-compliance-aup.md` §4.
- **Scope:** takedown requests for redistributed third-party content
  (models, templates, fixtures) and for user content handled by the
  service. The intake queue + 72h SLA are the AUP commitment; the
  queue itself ships with the Phase 4 status page.
- **What a takedown cannot ask for:** Detag does not claim removal
  of invisible/latent watermarks (SynthID-class marks have no public
  detector and no verified removal method — AUP §3); provenance
  stripping is OFF and gated behind the Phase 6 legal-review gate
  (AUP §5). Copy says only: "Removes visible marks from AI media you
  own, with a verifiable no-quality-loss report."

## Verification

- `just registry-pin-check` — pins agree with the registry.
- `just integrity-check` — fixture/template/eval-fixture/calibration
  manifests + registry pins agree (P2-100).
- `scripts/license_audit_check.py` — every registered model has an
  audit row, no copyleft ships (P2-097).
