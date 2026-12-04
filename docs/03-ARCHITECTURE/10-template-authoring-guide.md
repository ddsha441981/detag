# Template authoring guide (P2-032)

How to add a badge template to the Detag template pack: render,
manifest, eval, ship. This guide is the authoring workflow; the
versioning rules it relies on live in
`docs/03-ARCHITECTURE/09-template-registry-versioning.md` (§1 the pin,
§3 the six-step upgrade procedure), and the pack format itself is
specified in `templates/README.md`. Read those two first — this guide
does not restate them, it walks the steps.

## §0 What a template is

A template is one synthesized mark the NCC multi-scale matcher
(P2-024, ADR-0088) looks for: either a **badge** — a translucent
rounded-rectangle pill with centred text — or a **text** mark —
transparent text only, no background shape. Both kinds are RGBA
PNGs with an alpha channel, rendered by `scripts/templates_gen.py`
(Pillow only, fixed seeds, deterministic), never hand-edited or
scraped.

The v1 pack (`templates/prod/`, `pack_version: 1`) has 8 templates:

| Name | Kind | Text | Size (px) |
| --- | --- | --- | --- |
| `badge-ai-generated` | badge | AI GENERATED | 480 × 120 |
| `badge-made-with-ai` | badge | Made with AI | 480 × 120 |
| `badge-ai` | badge | AI | 160 × 120 |
| `badge-sparkle-ai` | badge | AI (+ sparkle glyph) | 200 × 120 |
| `text-ai-generated` | text | AI GENERATED | 640 × 80 |
| `text-made-with-ai` | text | Made with AI | 640 × 80 |
| `text-generated-with-ai` | text | Generated with AI | 720 × 80 |
| `text-ai` | text | AI | 160 × 80 |

Naming rules: kebab-case, `badge-*` for badges, `text-*` for text
marks; the file name is the template name + `.png`
(`badge-ai-generated.png`). A name must be unique in the pack — the
loader (`crates/engine/src/template_pack.rs`, P2-023) reads the
manifest, and the matcher reports matches by template name, so a
duplicate name is a silent misattribution, not a loud error.

## §1 Render — add one row to the generator

There is exactly one place a template is defined:
`TEMPLATES` in `scripts/templates_gen.py`. Add one tuple:

```python
# name, kind, text, font_size, width, height, bg(RGBA), fg(RGBA),
# corner_radius (badges only; 0 for text marks)
("badge-ai-studio", "badge", "AI STUDIO", 44, 480, 120,
 (255, 255, 255, 217), (30, 30, 30, 255), 24),
```

The fields, and what they constrain:

- **kind** — `"badge"` or `"text"`. Badges get a rounded-rectangle
  fill (`bg`) with `corner_radius` (24 in every v1 badge) and the
  text centred inside it; text marks are drawn on a fully
  transparent canvas (`bg` `(0, 0, 0, 0)`) with `corner_radius` 0.
  Do not invent a third kind — the matcher, the manifest schema
  (`deny_unknown_fields`, P2-023) and the eval all key on these two.
- **text** — generic wording only (see §5). Keep it short: the
  render centres the text with `draw.textlength`, so an over-long
  string silently overflows the canvas edge instead of failing.
  Check the rendered PNG by eye before committing.
- **font_size** — 44–64 in v1. The font comes from the system path
  (`/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf` first,
  LiberationSans as fallback) and the generator **fails loudly**
  if no font is found — a silent fallback font would change the
  pixels, so there is deliberately no silent fallback.
- **width / height** — the template's native size. The matcher
  searches the manifest `scales` `[0.5, 0.75, 1.0, 1.5, 2.0]`
  around it, so a template does not need to be authored at every
  size — but the native size is the 1.0 scale, and a template
  authored tiny (e.g. 80 px wide) has no detail left at 0.5.
- **bg / fg (RGBA)** — badges in v1 use a near-opaque pill
  (`alpha` 204–217) with a fully opaque foreground (`alpha` 255);
  text marks use a slightly translucent foreground (`alpha` 200)
  on transparency. The alpha is load-bearing: the matcher is a
  zero-mean NCC over visible pixels, so a fully transparent
  template matches nothing and a fully opaque one matches
  everything flat.
- **corner_radius** — 24 for badges, 0 for text. Only
  `badge-sparkle-ai` draws anything besides the pill + text (a
  sparkle glyph left of "AI", `draw_sparkle` in the generator) —
  if a new template needs a glyph, add the drawing code to
  `render_template` in the same commit, not a second template row.

Matcher settings are **not** per-template: `MATCH_PARAMS` in the
same file sets them per kind — badge `match_threshold` 0.80, text
0.75, both `scales` `[0.5, 0.75, 1.0, 1.5, 2.0]`. Do not tune a
threshold to make one template pass (P2-027 owns calibration; the
per-template raw thresholds are unchanged by it). If a new
template cannot clear its kind threshold on its own fixtures, the
template is wrong, not the threshold.

Then regenerate both packs (dev + prod are rendered by the same
tooling from the same seeds, so their pixels are identical — only
the pack label, directory and file prefix differ):

```sh
just templates-gen    # regenerate both packs in place
just templates-check  # regenerate to temp, compare bytes + manifest checksums
```

`just templates-check` must be green before anything else. It also
runs in CI, so a pack that drifts from its generator fails the
build, not just a local check.

## §2 Manifest — generated, never hand-edited

`just templates-gen` writes `templates/<pack>/manifest.json`
alongside the PNGs. Per template it records `name`, `file`,
`sha256`, `bytes`, `kind`, `width` / `height`, `has_alpha`, and
`params` (render text, font, sizes, RGBA colours, corner radius,
plus the kind's `match_threshold` and `scales`). Pack-level it
records `pack`, `pack_version`, `label`, `generator`,
`generator_version`, `source: "synthesized"`, and `tool_versions`
(Pillow version included — a Pillow upgrade that changes pixels
shows up as a checksum drift, not a silent re-render).

Rules that follow from the manifest being generated:

- **Never hand-edit a PNG or a manifest.** A shipped version's
  files are never mutated in place — bump the version, regenerate,
  commit (templates README; registry doc §1). The loader verifies
  every file against its manifest sha256 at load, so a hand-edited
  PNG fails closed instead of matching wrong.
- **Bump `PACK_VERSION`** (`scripts/templates_gen.py`, currently
  `1`) when a template is added, removed, or re-rendered. The
  version bump is part of the same ticket as the template change,
  never a separate commit — a pack and its version ship together.
- **`source` stays `"synthesized"`.** The loader enforces it
  (`TemplatePack::load_pinned` fails closed on any other value).
  A template whose pixels came from anywhere else does not enter
  the pack — see §5.

## §3 Eval — prove the new template before shipping it

Adding a template changes what the matcher can claim, so the eval
is part of authoring, not an afterthought. All three commands run
against the pinned pack (`PF_TEMPLATE_PACK_VERSION`, default `1`):

```sh
just eval-fixtures-gen    # rebuild the 68-fixture eval set from the new pack
just eval-fixtures-check  # prove the committed fixtures match the generator
just eval                 # badge precision/recall on the synthetic set
```

What each step proves:

1. **Fixtures.** `just eval-fixtures-gen` (`scripts/eval_fixtures_gen.py`,
   P2-026) composites every pack template over 4 synthetic
   backgrounds × 2 placements (corner + centre, canvas 800×450,
   scale 1.0) plus 4 clean controls — 68 fixtures in
   `crates/engine/tests/fixtures/detect-eval/`. The generator
   loads the **committed** prod PNGs and verifies each against
   `templates/prod/manifest.json` (sha256 + bytes) before
   compositing, so fixtures built from a tampered pack are
   refused. A new template automatically gains its 8 marked
   fixtures (4 backgrounds × 2 placements); a removed template
   loses its 8. Run `just eval-fixtures-check` after regenerating
   — it is the drift proof, and it runs in CI.
2. **Eval.** `just eval` (thin `[[bin]] pf-eval`, P2-028) runs
   the matcher (`match_pack_with_priors`, `top_k` 4, default
   priors) over the 68 fixtures and reports badge
   precision/recall at IoU `>= 0.8`. The v1 baseline (pack v1,
   `template-pack-prod-1`): **TP 32 / FP 6 / FN 0 — precision
   0.8421, recall 1.0000**. Record the before/after numbers in
   the ticket's ADR (registry doc §3 step 1–3): precision and
   recall must not regress. A regression is a finding, not a
   number to average away — root-cause it (usually a re-rendered
   template that no longer matches, or a threshold that moved)
   before proceeding. The 6 baseline FPs are the known text
   cross-template matches (ADR-0092); a new template must not
   add to them.
3. **Golden gate.** The P2-030 golden suite
   (`crates/engine/tests/golden.rs`) asserts, per badge fixture,
   best own-template IoU `>= 0.8`, and zero matches on every
   clean fixture. A new badge template is automatically covered
   (the suite guards its own coverage from the manifest, so a
   shrunk manifest cannot silently weaken the gate). Text
   fixtures are negative controls until P2-035 (DBNet): the NCC
   matcher never matches a text template on its own fixture, so
   any text-fixture match is a false claim, not a detection —
   do not "fix" it by asserting zero FP on text fixtures; the
   text gate belongs to P2-035.
4. **Calibration.** The calibration params depend on the pack:
   run `just calibrate` to regenerate
   `crates/engine/tests/fixtures/detect-eval/calibration.json`
   (P2-027, logistic fit on raw NCC scores; accept at calibrated
   confidence `>= 0.5`), and confirm `just calibrate-check` is
   green. The old params must never be carried over to a new
   pack.

## §4 Ship — one pack upgrade, one ticket

Shipping follows the registry doc §3 six-step procedure
(before-measure → bump the pack → evaluate before touching the
pin → bump the pin → re-fit calibration → verify + land). The
points an author most often gets wrong:

- **One pack upgrade = one ticket.** Do not batch a pack upgrade
  with unrelated work, and do not ship a pack whose eval regressed
  without recording why.
- **The pin bumps only after the eval.** Set
  `PF_TEMPLATE_PACK_VERSION` to the new version in
  `.env.example` (the config table regenerates with
  `just gen-config-table`) only once the new pack's eval numbers
  are recorded and clean. The merge to main ships the new pack +
  the new pin together — never one without the other.
- **Full `just verify` green**, one commit per the ticket-runner
  protocol (`docs/08-PROMPTS/02-TICKET-RUNNER.md`), ADR with the
  before/after eval numbers, checkbox ticked in the phase file,
  PROGRESS.md updated.

## §5 Legal note — synthesized only

This is the boundary the whole pack stands on, not a footnote:

- **Packs are synthesized only.** `source: "synthesized"` is
  enforced at load; the generator is the only author. No scraped
  assets, no third-party marks, no screenshots of someone else's
  watermark lifted into a template. A template that is not ours
  to synthesize does not enter the pack.
- **Generic wording only.** Every v1 template says something
  generic ("AI GENERATED", "Made with AI", "AI") — no brand, no
  stock-agency, no platform mark is synthesized or scraped. If a
  real mark ever needs detecting, that is a separate
  owner-approved decision: stock-agency mark signatures route to
  `needs_review` per the AUP — they are not removal targets, and
  they do not become templates by being common.
- **Eval fixtures are synthetic too** (P2-026 generator, fixed
  seeds, sha256-verified inputs). No user images are ever used as
  eval data, and no user image is ever committed as a fixture.
- **Ownership attestation + AUP still apply to the detection
  path itself.** The pack measures what the matcher can find; it
  does not decide what may be removed. A detection is a claim
  about pixels, not a permission to remove — the removal decision
  stays with the attestation + AUP checks that own it.

## §6 Authoring checklist

- [ ] One row added to `TEMPLATES` in `scripts/templates_gen.py`
      (name, kind, text, font, size, RGBA, radius); no new kind invented.
- [ ] `PACK_VERSION` bumped (old + 1) in the same ticket.
- [ ] `just templates-gen` + `just templates-check` green.
- [ ] Rendered PNG checked by eye (no text overflow, pill intact).
- [ ] `just eval-fixtures-gen` + `just eval-fixtures-check` green
      (new template's 8 fixtures present, manifest sha256-verified).
- [ ] `just eval` recorded before/after; precision/recall not regressed.
- [ ] `just calibrate` re-run; `just calibrate-check` green.
- [ ] `just verify` green; ADR with before/after numbers; pin bumped
      with the pack; commit per the ticket-runner protocol.
- [ ] Legal note (§5) re-read: synthesized only, generic wording only,
      no user images as fixtures.
