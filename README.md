# Detag

[![CI](https://github.com/ddsha441981/detag/actions/workflows/ci.yml/badge.svg)](https://github.com/ddsha441981/detag/actions/workflows/ci.yml)

Detag removes watermarks, badges and overlaid marks from AI-generated
images and videos that the user owns or has rights to — with a hard,
machine-verified promise: the output is indistinguishable from the input
everywhere except the removed regions. No resizing, no recompression soup,
no blurred smudges. Every job returns a quality report (image SSIM ≥ 0.98
and PSNR ≥ 38 dB on unmasked pixels; video VMAF ≥ 93; audio bit-exact).

Rust backend (Axum + Postgres + Redis + S3-compatible storage), LaMa ONNX
inpainting, Next.js console, admin panel, JWT auth, plans + billing,
quality gates, observability. Provenance marks (C2PA) are preserved by
default; stripping them is a gated feature, and invisible-watermark
(SynthID-class) removal is research-only — see the compliance doc.

## Status (2027-01-02)

**v0.11.0** released 2027-01-02 (tag `v0.11.0`) — epic E2.10
(Model & asset governance) is 6/6 tickets done, COMPLETE, Phase 2
at 102/102 — COMPLETE, 318/672 overall (Phase 0: 105/108,
Phase 1: 111/111). 2,209 tests green (`just verify`), CI #229 on
the v0.10.0 push fully green (streak 2: #228 + #229); Commits #197
stays red (lowercase merge subject, historical, not rewritten).

Live now: JWT auth + email verify, API keys (create/rotate/revoke,
per-key rate limits), roles + permission matrix, plans/quota/feature
flags, Stripe + Razorpay billing (checkout, webhooks, subscriptions,
proration, invoices, dunning, refunds), usage counters + usage API,
admin usage view + CSV export, reconciliation, abuse spike detection,
support tooling (user view/lookup, quota grants, refund guidance,
ticket notes), email preferences + 21-template matrix.

Not built yet: the job pipeline (Phase 3, E3.1 Jobs domain next —
current ticket P3-001 Jobs service + state machine) and the wiring
of the engine into jobs — job creation is a 501 stub, so no watermark
can be removed through the API yet. No console (Phase 4), no video
pipeline (Phase 3 video epics), nothing deployed.

Live in E2.1: media sniffing (incl. TIFF + AVIF), the image decoder
matrix, EXIF + ICC + orientation handling, dimension guards, the decode
memory budget, SHA-256 + perceptual hashing, and the wired intake suite
— all parse-only / in-process so far, with the intake spec pinning the
contract (formats, error codes PF-2001/2003/2005/2007, budgets).

Live in E2.2: region types with a versioned serde schema, the RLE mask
codec (fuzz-proven), morphology + feather/blend ops, NMS region merge,
the tile planner, coordinate-space conversions, mask serialization in
events, the mask suite, the visualizer dev CLI, and the mask ops guide
— all parse-only / in-process so far, with no detector caller yet (E2.3).

Live in E2.3: the template pack format, the NCC multi-scale matcher
(4K in ~1 s), position priors, badge template synthesis, confidence
calibration, the template registry with versioning, the CPU path
decision, template golden tests, and the detection perf bench (pipeline
910.9 ms on 4K) — plus the template authoring guide — all parse-only /
in-process so far, with no detector caller yet (E2.4).

Live in E2.4: the ort runtime bootstrap, the model registry with
download + sha256 verification, PP-OCRv5 DBNet text detection (tight-box
IoU >= 0.5, 31/32 golden fixtures), the EAST alternative behind a flag,
the overlay-vs-scene classifier, the detection result schema, batched
inference, the threshold tuning harness, the YOLOv8n logo spike (NO-GO
for v1 — training deferred, no GPU host), model golden tests, the
detection perf bench (4K text-det 231 ms), and the model cards — all
parse-only / in-process so far, with no inpainter caller yet (E2.5).

Live in E2.5: the LaMa ONNX runner, the tile engine for large masks,
the pure-Rust Telea fallback, colour match, feathered paste-back,
hi-res mode, determinism tests, the backend selection policy, the
inpaint perf bench, memory caps (1 GiB estimate / 2 GiB RSS), the GPU
feature flag (CPU stays default), the INT8 spike (NO-GO — below the
SSIM floor, FP32 stays), the inpaint golden suite (unmasked PSNR
>= 38 dB / SSIM >= 0.98), and the inpainting guide — library code so
far, with no job caller yet (E2.8 facade / Phase 3 wiring).

Live in E2.6: the encode policy engine (output format always equals
source format), the JPEG path (source-quality estimate, quality
ladder, 4:4:4), PNG lossless verify, WebP/AVIF policies, ICC
preservation (byte-identical), EXIF/XMP strip-by-default, DPI/aspect
preservation, output naming/keys, the encode bench + suite, the
corrupted-output guard (PF-4006 — corrupt output never delivered),
and the format matrix doc — library code so far, with no job caller
yet (E2.8 facade / Phase 3 wiring).

Live in E2.7: the SSIM (gaussian 11x11 σ=1.5) + PSNR implementations
with complement primitives, the masked metric service
(`masked_metrics` — fail-closed on fully-masked / empty-mask /
non-finite), the gate evaluation with thresholds (SSIM ≥ 0.98 /
PSNR ≥ 38 dB on the mask complement, failure reasons), the
auto-retry policy (one stronger retry, then quality_failed), report
persistence (`quality_reports` rows, 6 h TTL, purge), the metric
validation suite (degraded outputs provably fail the gate), the LPIPS
calibration (candidate informational floor ≤ 0.01, tone blind spot
stands), and the metrics doc (`docs/metrics.md` — math, complement
rationale, anti-gaming) — library code so far, with no job caller
yet (E2.8 facade / Phase 3 wiring).

Live in E2.8: the `Engine` trait + pipeline (`Engine::process`
returns {output, mask, report}; Detect/Plan/Inpaint/Encode/QC stage
traits composable), dry-run mode (mask + detections only, no pixel
edit), metadata_only mode (EXIF strip, C2PA preserve, pixels
bit-exact), the `pf-engine` CLI (inspect, backend/tiles/dry-run
flags, mask/report/result outputs), the CLI test suite (exit codes,
report schema, determinism — two runs same hash), the golden
regression runner (`just golden`, CI job on engine changes), engine
version stamping (engine + model versions in every report),
crash-safe temp management (per-job uuid temp dir, drop cleanup +
boot sweep, disk budget guard), and the engine architecture doc
(`docs/03-ARCHITECTURE/12-engine-architecture.md` — stage graph,
extension points, determinism, failure contract) — library + CLI
code so far, with no job caller yet (Phase 3 wiring).

Live in E2.9: the hints API schema (box/polygon hints, validated,
PF-2008), hint-to-mask rasterization with policy dilation, auto +
manual merge (hints precedence in union mode), the hint validation
UX contract (field-level error shapes, api-spec section), the hint
suite, detect_only wiring end-to-end via the worker (mask +
detections, no pixel edit, counts as an image job), and the manual
mode guide (`docs/manual-mode-guide.md` — when to use, expected
quality behavior, screenshot flow for Phase 4) — library + API code
so far, with no job caller yet (Phase 3 wiring).

Live in E2.10: the license audit (`scripts/license_audit_check.py`
against `docs/models.md`), the ONNX export scripts
(`scripts/export_onnx.py`, sha-gated), the registry pinning table
(`models/models.toml` + `models/registry.json`, machine-checked),
the asset integrity CI job (`just integrity-check` — fixtures,
templates, eval fixtures, calibration, registry pins), the
redistribution statement (`docs/REDISTRIBUTION.md` + `NOTICE` —
what ships and what does not), and the governance ADR (ADR-0162 —
only synthesized templates + permissively licensed models, no
scraped watermark assets ever) — docs + machine gates so far, with
no job caller yet (Phase 3 wiring).

## Known limitations (measured, 2026-12-07)

Honest limits of what is built so far — stated plainly, with the
numbers behind them (full detail: `docs/09-STATE/DECISIONS.md`
ADR-0105, ADR-0104).

- **Text detection is measured against the tight glyph box, not the
  manifest box.** The text-detection golden gate (`textdet_golden`)
  requires IoU `>= 0.5` against the tight glyph box (the template
  PNG's alpha bbox offset by the placement). The manifest box is the
  template *placement* box — it includes transparent padding around
  the glyphs — so a perfect detector returning the exact glyph box
  scores only ~0.34 against it (e.g. `text-ai-generated`: tight
  glyphs 409x43 inside a 640x80 placement box). The 0.6 manifest-box
  bar from the original spec is unachievable by measurement, not by
  detector failure, and was replaced by owner decision (ADR-0105,
  option B) rather than gamed.
- **DBNet returns the glyph core, so tight-box IoU straddles the bar
  by geometry, not by quality.** The detector returns the x-height
  band widened by the unclip, shorter than the full
  ascender-to-descender extent: against the tight box, 26/32 text
  fixtures pass 0.6, 5 near-miss at 0.54–0.57, and 31/32 pass 0.5
  (min non-miss 0.539). The 0.5 bar is set by that geometry.
- **One known detector miss: 2-letter "AI" on a busy background.**
  `text-ai-noise-blocks-corner.png` — the 2-letter "AI" mark (tight
  57x47) on the noise-blocks background at corner placement — is not
  detected (the detector returns only a 3x2 speck). The mark is
  human-legible and its centre twin detects fine (tight-IoU 0.72),
  so this is a real detector limitation, not a fixture defect. The
  golden gate runs on 31/32 text fixtures with this one excluded by
  name, explicitly — never silently — and it is recorded for the
  P2-044 model cards.
- **Clean images: zero false positives.** All 4 clean fixtures
  return 0 regions from the real detector (the spec tolerates at
  most 1 low-confidence region).
- **YOLO training is deferred — no GPU host.** Training a YOLOv8n
  badge detector needs a GPU host; this VM has none and no
  ultralytics here. v1 ships the NCC template-matching heuristics
  (ADR-0005); the 520-sample YOLO dataset (P2-041, YOLO-exported,
  drift-checked) waits in the repo. Training is NOT approved — it
  needs an owner decision on a host/budget (owner-input-needed #11).
  The P2-041 spike measured the heuristics' headroom, not a model's
  win: overall F1 0.1966 (TP 58 / FP 12 / FN 462), novel-logo F1
  0.0541 — so no trained model ships in v1.
- **Tiled inpainting refuses images whose tile accumulator would
  exceed 1 GiB.** The blend accumulator covers only the tiles'
  union bbox at 16 B/px, and the estimated peak must fit under
  the 1 GiB cap before any tile runs (ADR-0108 §4) — so a
  full-mask 8000×8000 image (1 GiB accumulator alone) is refused
  rather than OOM-killed. Typical masks are far smaller; the
  per-job hard RSS budget (P2-054, 2 GiB, PF-4005) owns the general
  cap.
- **LaMa fills wide, full-span holes dark.** On a flat gradient,
  a 224 px full-width band scores only ~19 dB masked PSNR even
  single-pass (the middle of the hole comes out ~25 levels too
  dark — the marked 40-grey drags the interior, and a full-span
  mask leaves no lateral context), and the vertical twin scores
  ~17 dB (ADR-0108 §6). Realistic marks (a 600×40 text line)
  score 44 dB tiled. Wide full-span marks are a model limit,
  not an engine defect: the tile engine must not degrade the
  model, and on the strip fixture it beats the single pass by
  ~20 dB.

## Docs

The full build plan and spec live in [`docs/`](docs/) (the agent kit):
start at [`docs/00-AGENT-BOOT.md`](docs/00-AGENT-BOOT.md), then
[`docs/01-WORKFLOW.md`](docs/01-WORKFLOW.md). Product overview:
[`docs/02-REQUIREMENTS/01-product-overview.md`](docs/02-REQUIREMENTS/01-product-overview.md).
Compliance and acceptable use:
[`docs/02-REQUIREMENTS/05-compliance-aup.md`](docs/02-REQUIREMENTS/05-compliance-aup.md).

## Develop

```sh
cp .env.example .env   # dev placeholders only, never real secrets
just dev               # build + start api/worker, wait for /healthz
just verify            # fmt + clippy -D warnings + tests
just deny              # RUSTSEC advisories + license allow-list
just secrets           # gitleaks full-repo scan
just env-check         # .env.example drift vs code + runbook
```

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for toolchain, commits and the
definition of done.

## Ops quickstart

Three commands to a working stack (dev placeholders only — never real
secrets; the full deploy is the runbook's "First deploy" section):

```sh
cp .env.example .env   # 1. config (dev placeholders)
just dev               # 2. build + start api/worker, migrate + seed, wait /healthz
just smoke --skip-up   # 3. prove it: healthz/readyz, ping job through the worker
```

`just dev` uses compose (base+dev) when docker runs and falls back to
native postgres/redis + native binaries on this VM (DOCKER-001 —
containers cannot start here). On a docker machine use `just smoke`
(full compose up) instead of `--skip-up`. If smoke fails, diagnose in
this order: `docker compose ps` → that service's logs → `curl
localhost:8080/readyz` (the per-component table names the down
dependency). Full detail:
[`docs/06-DELIVERY/03-deploy-runbook.md`](docs/06-DELIVERY/03-deploy-runbook.md).

### Ports (dev stack)

| Service | Port | Notes |
| --- | --- | --- |
| api | 8080 | `http://127.0.0.1:8080` — `/healthz`, `/readyz`, `/docs` (Swagger, dev only) |
| web (console placeholder) | 3000 | dev only; the real console lands in Phase 4 |
| postgres | 5432 | dev only — internal network in prod |
| redis | 6379 | dev only — internal network in prod |
| minio (S3) | 9000 | dev only — internal network in prod |
| minio (console) | 9001 | dev only, not published in prod |
| mailhog (UI) | 8025 | dev only; SMTP :1025 internal — dev mail never leaves the stack |
| api metrics | 9090 | dev only |
| worker metrics | 9092 | dev only |
| caddy | 80 / 443 | prod only — the only published ports in prod; auto-TLS for `PF_DOMAIN` |

### Troubleshooting (top 5)

| Symptom | Cause | Fix |
| --- | --- | --- |
| `docker: not found`, or containers fail to start | No working docker on this VM (DOCKER-001) | Use `just dev` — it falls back to the native stack automatically; live compose waits for CI |
| `just dev` / `just verify` fails on postgres or redis refused | A VM reset wiped the native services (ASSUMPTION-010) | `pg_ctlcluster 16 main start`, recreate the `pf` role/db from `.env`, restart redis detached (`setsid redis-server /etc/redis/redis.conf --daemonize yes --save "" --maxmemory 256mb --maxmemory-policy allkeys-lru`) — see `docs/09-STATE/ISSUES.md` |
| `/readyz` reports storage or models DOWN | Expected on the native stack (no MinIO here); under compose the bootstrap didn't complete | Native: ignore the warning — smoke fails only when db or redis is down. Compose: `docker compose ps` + `docker compose logs bootstrap` |
| Port already in use (`:8080`, `:5432`, `:6379`) | A leftover stack (or host postgres/redis) already holds it | Stop the other stack (`docker compose down`, or kill the leftover binary); or change the port in `.env` (`PF_API_PORT`) |
| `just verify` red on `sigterm_drains_in_flight_request_and_exits_zero` | Known flaky race, not a regression (FLAKY-001) | Re-run `just verify` until green; the test passes in isolation |

## License

Apache-2.0. See [`LICENSE`](LICENSE).
