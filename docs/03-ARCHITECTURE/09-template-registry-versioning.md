# Template registry versioning (P2-028, ADR-0092)

How a template pack version is pinned, how a pack upgrade is
evaluated, and the exact procedure for shipping a new pack
version. The registry is the committed `templates/` tree plus the
config pin — there is no pack server, no download step, and no
runtime pack swap (P2-029 keeps matching CPU-first; a pack ships
with the release that carries it).

## §1 The pin

| Item | Value | Source |
| --- | --- | --- |
| Pinned version | `PF_TEMPLATE_PACK_VERSION` (default `1`) | core config (`crates/core/src/config.rs`), `.env.example`, runbook, config reference |
| Pack's own version | `pack_version` (integer, `>= 1`) | `templates/<pack>/manifest.json` |
| Enforcement | `TemplatePack::load_pinned(dir, expected)` fails closed on mismatch (`VersionMismatch`) | `crates/engine/src/template_pack.rs` |
| Traceability | `detector_id()` = `template-pack-{pack}-{version}` | stamped into quality reports (quality policy §5) |

Rules:

- The pinned version and the shipped pack's `pack_version` must
  agree. A deployment that loads a pack of any other version fails
  at load — a stale or unreviewed pack can never silently serve.
- `pack_version` bumps when a template is added, removed, or
  re-rendered. A shipped version's files are never edited in place;
  the generator (`scripts/templates_gen.py`) writes the new version
  and `just templates-check` proves the bytes.
- The pin bumps only as part of an upgrade ticket (see §3). Never
  bump the pin to match a pack that has not been evaluated.
- `pf-calibrate` and `pf-eval` both load through `load_pinned`
  with the configured version, so calibration data and eval numbers
  always describe the pinned pack, never a stray directory.

## §2 The detection eval

`just eval` (thin `[[bin]] pf-eval`, `crates/engine/src/bin/eval.rs`)
runs the matcher (`match_pack_with_priors`, `top_k` 4, default
priors) over the P2-026 synthetic eval set — 68 fixtures
(`crates/engine/tests/fixtures/detect-eval/`): 64 marked (8
templates × 4 backgrounds × 2 placements) + 4 clean — and reports
badge precision/recall:

| Count | Meaning |
| --- | --- |
| TP | A badge fixture whose OWN template matches at IoU `>= 0.8` with the manifest box (the P2-030 golden threshold; at most one TP per fixture). |
| FP | Every other returned match: wrong template on any fixture; any match on a clean fixture; an own-template badge match below IoU 0.8 (a claimed detection that fails the bar); any match on a text fixture. |
| FN | A badge fixture with no TP. |

Precision = TP / (TP + FP); recall = TP / (TP + FN). Precision
is 1.0 when nothing was returned at all (no false claim made);
recall is 0.0 when no badge fixture was detected.

Scope notes (read before quoting the numbers):

- This is a **badge** eval. Text fixtures are negative controls
  until P2-035 (DBNet): the NCC matcher never matches a text
  template on its own fixture (ADR-0091), so any text-fixture
  match is a false claim, not a detection.
- The set is synthetic and near-separated for the NCC matcher
  (positives cluster ~0.99) — the numbers measure regressions on
  the pack we ship, not real-world precision/recall.
- `pf-eval` has NO pass/fail gate. The golden gate belongs to
  P2-030. The eval's job is a before/after comparison for an
  upgrade ticket, not a release verdict.

Baseline (pack v1, `template-pack-prod-1`, measured by the P2-028
run — `just eval`): **TP 32 / FP 6 / FN 0 — precision 0.8421,
recall 1.0000** (68 fixtures: 32 badge, 36 non-badge incl. 4
clean). The next upgrade ticket re-measures and compares against
these numbers.

## §3 Upgrade procedure

One pack upgrade = one ticket. Do not batch a pack upgrade with
unrelated work, and do not ship a pack whose eval regressed
without recording why.

1. **Before — measure the old pack.** On the current tree, run
   `just eval` and copy the TP / FP / FN / precision / recall
   line into the ticket's ADR (or note). This is the "before"
   number.
2. **Bump the pack.** In the generator, set the new
   `pack_version` (old + 1) and make the template change
   (add / remove / re-render). Regenerate with
   `just templates-gen`; verify with `just templates-check`
   (bytes + manifest checksums). The old pack's files are never
   edited in place.
3. **Evaluate the new pack — before touching the pin.** Run
   `just eval` against the new pack directory (temporarily point
   the eval at it, or run `pf-eval` from a worktree where the
   new pack is already in `templates/prod` but the pin is still
   the old version — the load will fail closed, which is the
   point: do NOT bump the pin yet). Record the "after" numbers.
   Compare: precision and recall must not regress against the
   "before" numbers. A regression is a finding, not a number to
   average away — root-cause it (usually a re-rendered template
   that no longer matches, or a threshold that moved) before
   proceeding.
4. **Bump the pin.** Set `PF_TEMPLATE_PACK_VERSION` to the new
   version in `.env.example` (+ runbook row if the meaning
   changed; the config table regenerates with
   `just gen-config-table`). Now `just eval`,
   `just calibrate`, and `just templates-check` all run against
   the new pack.
5. **Re-fit the calibration.** The calibration params depend on
   the pack: run `just calibrate` to regenerate
   `calibration.json`, and confirm `just calibrate-check` is
   green. The old params must never be carried over to a new
   pack.
6. **Verify + land.** Full `just verify` green, one commit per
   the ticket-runner protocol, ADR with the before/after eval
   numbers, checkbox ticked in the phase file, PROGRESS.md
   updated. The merge to main ships the new pack + the new pin
   together — never one without the other.

## §4 Compliance

- Packs are synthesized only (`source: "synthesized"`, enforced
  at load; generator `scripts/templates_gen.py`). No scraped
  assets, no third-party marks — a template that is not ours to
  synthesize does not enter the pack.
- The eval fixtures are synthetic too (P2-026 generator, fixed
  seeds, sha256-verified inputs). No user images are ever used as
  eval data.
- Ownership attestation + AUP still apply to the detection path
  itself (P2-030 owns the golden tests; the eval tool measures
  the pack, it does not decide what may be removed).
