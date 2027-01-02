# Detag task runner. `just --list` shows all recipes.
# Lint policy: clippy runs with `-D warnings`; an `#[allow]` needs a
# justification comment next to it (see CONTRIBUTING.md, "Lint policy").

set dotenv-load := false

# Database tasks live in db.just (`just db::reset`, `just db reset`).
mod db

# Queue tasks live in queue.just (`just queue::requeue-stuck`).
mod queue

# sqlx `query!` macros compile offline from the checked-in `.sqlx/`
# data (P0-041); a live DB is only needed when regenerating it
# (`just sqlx-prepare`). Without this, every cargo build/test would
# need DATABASE_URL set.
export SQLX_OFFLINE := "true"

# Format all Rust code.
fmt:
    cargo fmt --all

# Check formatting without changing files.
fmt-check:
    cargo fmt --all -- --check

# Lint the workspace; warnings are errors.
lint:
    cargo clippy --workspace --all-targets -- -D warnings

# Lint commit messages for the conventional-commit policy (P0-006, NFR-52).
# Default: the HEAD commit only; pass e.g. '--range main~3..HEAD' for more.
lint-commits args="--single HEAD":
    python3 scripts/lint_commits.py {{args}}

# Unit-test the commit-message linter (stdlib unittest).
test-lint-commits:
    python3 -m unittest discover -s scripts -p "test_*.py"

# Supply-chain check: RUSTSEC advisories + license allow-list (P0-007).
# --all-features goes BEFORE `check`: cargo-deny takes feature flags at
# the top level (after the subcommand clap rejects them). CI's action
# passes --all-features by default, so local must match — CI-FAIL-033.
deny:
    cargo deny --all-features check

# Secret scan of the whole repo (P0-008); pre-commit scans staged changes.
secrets:
    gitleaks detect --source . --config .gitleaks.toml --verbose

# No literal secrets in compose (P0-105): secret vars in base/prod
# must be bare ${VAR} refs; dev-only files may carry the documented
# placeholders (pf/minioadmin/dev-fixed) and nothing else.
compose-secrets-check:
    python3 scripts/check_compose_secrets.py

# Coverage report (llvm-cov, lcov). Floors per docs/05-QUALITY/01-test-strategy.md.
# Report-only: prints the per-crate table via scripts/coverage_gate.py
# and exits 0 even below a floor (Phase 0/1 mode per P0-098). The gate
# is `just coverage-gate` — OFF until Phase 2, when CI flips to it.
# NOTE: llvm-cov rebuilds the workspace instrumented and re-runs the
# whole suite — ~12 min on this VM. The lcov.info it writes is the
# input to the gate script, so a plain `cargo llvm-cov` run can be
# checked later with `python3 scripts/coverage_gate.py`.
coverage:
    mkdir -p target/llvm-cov
    cargo llvm-cov --workspace --lcov --output-path target/llvm-cov/lcov.info
    python3 scripts/coverage_gate.py

# Coverage gate (P0-098): same report, but exits 1 if any crate is
# below its floor. OFF until Phase 2 — do not wire this into CI or
# `just verify` before the Phase 2 ticket flips the switch (see the
# test-strategy doc, "Coverage floors").
coverage-gate:
    mkdir -p target/llvm-cov
    cargo llvm-cov --workspace --lcov --output-path target/llvm-cov/lcov.info
    python3 scripts/coverage_gate.py --gate

# Release dry-run: prints the next version implied by the commits, writes
# nothing (P0-010). Generate the changelog stub with `just changelog`.
release-dry-run:
    cog bump --auto --dry-run

# Regenerate CHANGELOG.md from conventional commits (P0-010).
# cog 7 prints the changelog to stdout. The recipe prepends the
# hand-maintained head (docs/09-STATE/CHANGELOG-HEAD.md: status, what we
# faced, known issues) and appends the generated commit list — never edit
# the generated part by hand, re-run this recipe instead.
changelog:
    cog changelog > /tmp/cog-changelog.md
    cat docs/09-STATE/CHANGELOG-HEAD.md /tmp/cog-changelog.md > CHANGELOG.md

# Run the full unit + integration test suite.
test:
    cargo test --workspace

# Snapshot tests in check mode (P0-095): fails on any new or changed
# insta snapshot instead of writing it. Review with
# `cargo insta review`; accept with
# `INSTA_UPDATE=always cargo test -p detag-core --test snapshots`
# (or `-p detag-mailer` for the email snapshots, P1-029; `-p
# detag-engine --test detection_result` for the detection result
# schema, P2-038)
# only after reading the diff (see 05-QUALITY/01-test-strategy.md).
snapshots-check:
    INSTA_UPDATE=no cargo test -p detag-core --test snapshots
    INSTA_UPDATE=no cargo test -p detag-mailer --test snapshots
    INSTA_UPDATE=no cargo test -p detag-engine --test detection_result

# Property tests (P0-096): proptest harness, 1000 cases per property
# (config lives in the test files). Also runs in CI on every push
# and on the nightly job.
# The security smoke suite (P0-107), on its own. `just verify`
# runs it as part of the workspace suite.
security-smoke:
    SQLX_OFFLINE=true cargo test -p detag-api --test security_smoke

prop:
    cargo test -p detag-core --test prop

# Run one test N times in fresh processes to catch (or clear) a
# flake (P0-099). Name is cargo's substring filter. Exit 0 only if
# every run passed. Example:
#   just test-repeat sigterm_drains_in_flight_request_and_exits_zero 5
# (The spec wrote `just test:repeat` — just does not allow `:` in a
# recipe name, so this is the dash spelling in the repo's convention.)
test-repeat name n:
    python3 scripts/test_repeat.py {{name}} {{n}}

# List quarantined tests (P0-099): every #[ignore = "flaky:<issue>"]
# with its ISSUES.md entry status. Always exits 0 — a listing, not
# a gate. Also runs in the nightly job.
list-quarantined:
    python3 scripts/list_quarantined.py

# Engine benches (P0-097): criterion, fast defaults (10 samples,
# 3 s per bench — see crates/engine/benches/support.rs). Saves a
# `main` baseline and copies the estimate summaries to
# crates/engine/benches/baselines/ (committed). Full run:
# `cargo bench -p detag-engine -- --sample-size 100 --measurement-time 10`.
bench:
    cargo bench -p detag-engine --bench detect -- --save-baseline main
    cargo bench -p detag-engine --bench inpaint -- --save-baseline main
    cargo bench -p detag-engine --bench encode -- --save-baseline main
    cargo bench -p detag-engine --bench full_job -- --save-baseline main
    cargo bench -p detag-engine --bench decode -- --save-baseline main
    python3 scripts/bench_baseline.py

# Bench regression gate only (P2-067): fresh criterion `main`
# estimates vs the committed baselines, >10% mean regression
# fails (benchmarks doc rule). Run after a bench run, before
# bench_baseline.py overwrites the committed numbers.
bench-check:
    python3 scripts/bench_regression.py

# Verify gate: fmt + clippy + tests. (Compose smoke is `just smoke`,
# kept separate: it needs a working docker daemon, which this VM does
# not have (DOCKER-001); see ADR-0017 in docs/09-STATE/DECISIONS.md.)
verify: fmt-check lint test
    @echo "verify OK: fmt + clippy + tests green (smoke: see 'just smoke')"

# --- Phase 0 stubs: implemented by their own tickets (fail loudly until then) ---

# Start the full dev stack (compose deps, wait healthy, migrate, seed).
# Implemented in P0-012; steps whose tickets have not landed yet are
# reported as pending by scripts/dev.sh (see docs/09-STATE/ISSUES.md).
dev:
    bash scripts/dev.sh

# Apply pending sqlx migrations from migrations/ (P0-036, embedded
# Migrator — no sqlx-cli needed). Uses PF_DATABASE_URL (dev default
# when unset). Idempotent: a second run applies nothing.
migrate:
    cargo run --quiet -p detag-core --example migrate -- up

# Create a new reversible migration pair (P0-036):
# migrations/<UTC timestamp>_<name>.up.sql + .down.sql.
migrate-new name:
    cargo run --quiet -p detag-core --example migrate -- new {{name}}

# Revert the last applied migration (P0-036). DEV ONLY — the runner
# refuses any database that is not localhost, and only reversible
# migrations (an .up.sql/.down.sql pair) can revert.
migrate-revert:
    cargo run --quiet -p detag-core --example migrate -- revert

# Regenerate checked-in sqlx offline query metadata (P0-037).
# Needs sqlx-cli (`cargo install sqlx-cli --version 0.9.0 --locked
# --no-default-features --features postgres,rustls`) and a live,
# MIGRATED DB at PF_DATABASE_URL (run `just migrate` first — the
# macros expand against its schema). `SQLX_OFFLINE=false` is
# required: the justfile exports SQLX_OFFLINE=true for normal
# builds, and prepare's internal check must run online (P0-057:
# without it prepare wipes .sqlx/ and then fails to regenerate).
# With no query! macros yet this is a no-op ("no queries found") —
# it becomes real when the repo layer lands.
sqlx-prepare:
    SQLX_OFFLINE=false DATABASE_URL="${PF_DATABASE_URL:-postgres://pf:pf@localhost:5432/pf}" cargo sqlx prepare --workspace

# Fail if the checked-in .sqlx/ metadata is stale (P0-037; CI runs
# this after `just migrate`). Passes vacuously until query! macros
# exist — then it is the freshness gate.
sqlx-prepare-check:
    DATABASE_URL="${PF_DATABASE_URL:-postgres://pf:pf@localhost:5432/pf}" cargo sqlx prepare --workspace --check

# Seed plans + feature flags (P0-043). Idempotent: run twice,
# the second run changes nothing and never clobbers an admin edit
# (ON CONFLICT DO NOTHING). Uses PF_DATABASE_URL (dev default
# when unset). Needs migrations 0001 + 003 applied — run
# `just migrate` first (or `just db::reset`, which does both).
seed:
    cargo run --quiet -p detag-core --example seed

# Compose smoke (P0-090): up the dev stack, wait for healthz/readyz,
# enqueue a ping job, assert processed, print URLs. Runs in CI
# (the `smoke` job); on this VM docker cannot run containers, so
# the full run fails loudly (DOCKER-001) and the wait/ping/URL legs
# are provable with --skip-up against the native stack (`just dev`
# in another shell). See scripts/smoke.sh.
smoke args="":
    bash scripts/smoke.sh {{args}}

# Native-stack smoke probe (P0-082): enqueue a ping job on the
# pipeline queue and assert the worker processes it. Run with the
# api + worker up on the native stack; `just smoke` (P0-090) calls
# the same bin against the compose stack.
smoke-ping:
    cargo run --quiet -p detag-worker --bin smoke-ping

# Generate deterministic golden fixtures (P0-093): 24 marked images +
# 12 clean controls, 3 videos, expected-metrics envelopes, SHA256SUMS.
# Needs Pillow + numpy + ffmpeg (see fixtures/README.md for the
# reproducibility contract and the pinned versions).
fixtures-gen:
    python3 scripts/fixtures_gen.py

# Fail if committed fixtures drift from the generator (P0-093; CI runs
# this). Regenerates to a temp dir and compares bytes (images always;
# videos only when ffmpeg matches the recorded version — otherwise
# stream properties via ffprobe), envelope sha/bytes fields, SHA256SUMS.
fixtures-check:
    python3 scripts/fixtures_gen.py --check

# Generate synthesized template packs (P0-094): dev (SYNTHETIC-TEST-ONLY)
# + prod v1, 8 badge/text templates with alpha + manifests.
# Needs Pillow (see templates/README.md).
templates-gen:
    python3 scripts/templates_gen.py

# Fail if committed template packs drift from the generator (P0-094; CI
# runs this). Regenerates to temp and compares template bytes + manifest
# sha256/bytes fields + pack labels.
templates-check:
    python3 scripts/templates_gen.py --check

# Generate the detection-eval fixture pack (P2-026): the committed prod
# pack's 8 templates composited over 4 synthetic backgrounds at 2
# placements (64 marked) + 4 clean controls, with ground-truth boxes
# and a sha manifest. Needs Pillow (see the fixtures README).
eval-fixtures-gen:
    python3 scripts/eval_fixtures_gen.py

# Fail if committed eval fixtures drift from the generator (P2-026; CI
# runs this). Regenerates to temp and compares fixture bytes + manifest
# sha256/bytes/box fields + the fixture set.
eval-fixtures-check:
    python3 scripts/eval_fixtures_gen.py --check

# Regenerate the committed calibration data (P2-027): runs the matcher
# over the P2-026 eval fixtures, fits the logistic calibration, writes
# crates/engine/tests/fixtures/detect-eval/calibration.json.
calibrate:
    cargo run -q -p detag-engine --bin pf-calibrate

# Fail if the committed calibration data drifts from a re-fit (P2-027; CI
# runs this). Re-fits from the committed dataset (pure math, no matcher
# run) and compares params within 1e-6.
calibrate-check:
    cargo run -q -p detag-engine --bin pf-calibrate -- --check

# Fail if the human-authored pinning table drifts from the machine-read
# manifest (P2-099; CI runs this). Cross-checks models/models.toml
# against models/registry.json: same model ids, and per model the
# sha256, license and source agree exactly, with a non-empty version.
registry-pin-check:
    python3 scripts/registry_pin_check.py

# Asset integrity (P2-100): every committed asset manifest must agree
# with its source of truth — fixtures vs generator, template packs vs
# generator, eval fixtures vs generator, calibration vs re-fit, pinning
# table vs registry. One recipe so the CI integrity job and a local run
# execute exactly the same steps. The on-disk model-byte check
# (scripts/export_onnx.py verify) is NOT here: CI has no model files,
# so it would fail on missing files, not on drift; the manifest
# agreement above is the drift gate, and boot ensure_models + the
# P2-098 probe own the on-disk bytes.
integrity-check: fixtures-check templates-check eval-fixtures-check calibrate-check registry-pin-check
    @echo "integrity-check OK: fixtures + templates + eval-fixtures + calibration + registry pins agree"

# Detection eval on the synthetic set (P2-028): badge precision/recall
# over the P2-026 eval fixtures with the pinned prod pack. Prints the
# numbers; it has NO pass/fail gate — the upgrade procedure runs this
# before/after a pack upgrade and the upgrade ticket judges the delta.
eval:
    cargo run -q -p detag-engine --bin pf-eval

# Same eval as machine-readable JSON (P2-028).
eval-json:
    cargo run -q -p detag-engine --bin pf-eval -- --json

# Golden regression runner (P2-086): the full fixture suite end to end —
# every P2-026 detect-eval fixture through DefaultEngine::process with
# the pinned prod pack, one row per fixture + a summary table. FAILS
# (exit 1) when any fixture trips a quality-policy §2 floor (SSIM >=
# 0.98, PSNR >= 38 dB on the mask complement), dims/format drift, or a
# process/decode/report failure — the failing row names the tripped
# floor. Template-only detection, no model file, so this runs in CI.
golden:
    cargo run -q -p detag-engine --bin pf-golden

# Same golden run as machine-readable JSON (P2-086).
golden-json:
    cargo run -q -p detag-engine --bin pf-golden -- --json

# Overlay-vs-scene ablation (P2-037, ADR-0100): regenerates the
# committed table docs/eval/overlay-ablation-p2-037.md from the
# paired overlay/scene fixture sets. No pass/fail gate — the
# numbers are the measurement; P2-040 tunes weights/threshold.
eval-overlay:
    cargo run -q -p detag-engine --bin pf-eval -- --overlay > docs/eval/overlay-ablation-p2-037.md

# Same ablation as machine-readable JSON (P2-037).
eval-overlay-json:
    cargo run -q -p detag-engine --bin pf-eval -- --overlay --json

# Threshold tuning harness (P2-040, ADR-0103): regenerates the
# committed tables docs/eval/threshold-tuning-p2-040.md from the
# synthetic sets (badge NCC sweep + overlay sweep). No pass/fail
# gate — the numbers are the measurement; the harness recommends
# thresholds, it does not apply them. Takes ~6 min (one floor
# matcher pass per fixture).
eval-tune:
    cargo run -q -p detag-engine --bin pf-eval -- --tune > docs/eval/threshold-tuning-p2-040.md

# Same tuning sweep as machine-readable JSON (P2-040).
eval-tune-json:
    cargo run -q -p detag-engine --bin pf-eval -- --tune --json

# Generate the P2-041 logo dataset + YOLO export: 520 marked
# samples (448 known-template hard variants + 72 novel-logo
# variants) + 4 clean controls, with ground-truth boxes, a sha
# manifest, and a YOLO export (symlinked train images +
# normalized-xywh labels + data.yaml). Needs Pillow.
logo-dataset-gen:
    python3 scripts/logo_dataset_gen.py

# Fail if the committed logo dataset drifts from the generator
# (P2-041; the local drift set runs this). Regenerates to temp
# and compares fixture bytes + manifest sha256/bytes/box/variant
# fields + the fixture set + the YOLO export.
logo-dataset-check:
    python3 scripts/logo_dataset_gen.py --check

# Logo spike eval (P2-041, ADR-0104): runs the shipped NCC
# heuristics over the logo dataset and regenerates the committed
# table docs/eval/logo-spike-p2-041.md (overall + per-origin +
# per-variant P/R/F1). No pass/fail gate — the numbers are the
# ADR-0104 decision input. Takes ~50 min (one matcher pass per
# fixture at ~6 s; the full run is a measurement run, not a gate —
# the integration test covers a generated subset instead).
eval-logo:
    cargo run -q -p detag-engine --bin pf-eval -- --logo > docs/eval/logo-spike-p2-041.md

# Same logo eval as machine-readable JSON (P2-041).
eval-logo-json:
    cargo run -q -p detag-engine --bin pf-eval -- --logo --json

# Regenerate the committed OpenAPI document from code (P0-067).
# The spec is generated, never hand-edited: `just openapi-check`
# (CI) fails when this file drifts from the code.
openapi:
    mkdir -p docs/api
    cargo run --quiet -p detag-api --bin openapi > docs/api/openapi.json

# Fail if the committed OpenAPI document drifts from the code
# (P0-067; CI runs this). Regenerate with `just openapi`.
openapi-check:
    #!/usr/bin/env bash
    set -euo pipefail
    tmp="$(mktemp)"
    trap 'rm -f "$tmp"' EXIT
    cargo run --quiet -p detag-api --bin openapi > "$tmp"
    diff -u docs/api/openapi.json "$tmp" || { echo "openapi-check: docs/api/openapi.json is stale — run 'just openapi' and commit it" >&2; exit 1; }

# Regenerate the committed route table from code (P0-074).
# Generated, never hand-edited: `just route-table-check` (CI)
# fails when this file drifts from the code.
route-table:
    mkdir -p docs/api
    cargo run --quiet -p detag-api --bin route_table > docs/api/route-table.md

# Fail if the committed route table drifts from the code
# (P0-074; CI runs this). Regenerate with `just route-table`.
route-table-check:
    #!/usr/bin/env bash
    set -euo pipefail
    tmp="$(mktemp)"
    trap 'rm -f "$tmp"' EXIT
    cargo run --quiet -p detag-api --bin route_table > "$tmp"
    diff -u docs/api/route-table.md "$tmp" || { echo "route-table-check: docs/api/route-table.md is stale — run 'just route-table' and commit it" >&2; exit 1; }

# Fail if .env.example drifts from PF_* vars referenced in code or
# documented in the runbook table (P0-011).
env-check:
    python3 scripts/env_check.py

# Fail when a table exists in the migrations but not in the
# data-model doc, or vice versa (P0-045, NFR-52). Static only —
# it parses SQL files, no database needed. Runs in CI.
schema-docs-check:
    python3 scripts/check_schema_docs.py

# Validate the Postgres dev compose file (P0-034): parses, env
# interpolates, healthcheck + named volume render. Static only — it
# does not start containers (CI's postgres service container already
# holds :5432; the live `up --wait` check waits for E0.9's smoke,
# P0-090). Requires the docker compose plugin.
compose-db-check:
    docker compose -f ops/compose.db.yml --env-file .env.example config --quiet

# Validate the Redis dev compose file (P0-046): parses, env
# interpolates, healthcheck renders. Static only — it does not start
# containers (the live `up --wait` check waits for E0.9's smoke,
# P0-090). Requires the docker compose plugin.
compose-redis-check:
    docker compose -f ops/compose.redis.yml --env-file .env.example config --quiet

# Validate the MinIO dev compose file (P0-054): the static policy
# check first (bucket stays private — runnable anywhere, no docker
# needed), then `config --quiet` (parses, env interpolates,
# healthcheck renders). Static only — it does not start containers
# (the live `up --wait` + anonymous-access probe wait for CI/E0.9's
# smoke, P0-090). Requires the docker compose plugin.
compose-minio-check:
    python3 scripts/check_minio_policy.py
    python3 scripts/check_minio_lifecycle.py
    docker compose -f ops/compose.minio.yml --env-file .env.example config --quiet

# Validate the base compose file (P0-085): renders for no profile, dev
# and prod, and the service lists match the profile contract (web is
# dev-only). Static only — it does not start containers (the live `up`
# waits for CI/E0.9's smoke, P0-090). Requires the docker compose plugin.
# NOTE: the compose checks use --env-file .env.example (P0-085), not
# .env: `--env-file` fails when the file is missing, and a fresh
# checkout / CI has no .env — the example's dev defaults are what the
# checks need. `just dev` (the real dev flow) still uses the dev .env.
compose-base-check:
    docker compose -f ops/compose.base.yml --env-file .env.example config --quiet
    docker compose -f ops/compose.base.yml --profile dev --env-file .env.example config --quiet
    docker compose -f ops/compose.base.yml --profile prod --env-file .env.example config --quiet
    docker compose -f ops/compose.base.yml --profile dev --env-file .env.example config --services | grep -q '^web$'
    ! docker compose -f ops/compose.base.yml --profile prod --env-file .env.example config --services | grep -q '^web$'

# Validate the dev compose override (P0-086): base+dev renders with the
# dev conveniences (mailhog, published data/metrics ports, web). Static
# only — it does not start containers. Requires the docker compose plugin.
compose-dev-check:
    docker compose -f ops/compose.base.yml -f ops/compose.dev.yml --profile dev --env-file .env.example config --quiet
    docker compose -f ops/compose.base.yml -f ops/compose.dev.yml --profile dev --env-file .env.example config --services | grep -q '^mailhog$'
    docker compose -f ops/compose.base.yml -f ops/compose.dev.yml --profile dev --env-file .env.example config --services | grep -q '^web$'

# Validate the prod compose override (P0-087): base+prod renders with
# caddy as the only entry point (api port unpublished, data ports
# unpublished), PF_ENVIRONMENT: prod, mem caps, restart policies and log
# rotation. Static only — it does not start containers (the live `up`
# waits for CI/E0.9's smoke, P0-090). Requires the docker compose plugin.
compose-prod-check:
    docker compose -f ops/compose.base.yml -f ops/compose.prod.yml --profile prod --env-file .env.example config --quiet
    docker compose -f ops/compose.base.yml -f ops/compose.prod.yml --profile prod --env-file .env.example config --services | grep -q '^caddy$'
    ! docker compose -f ops/compose.base.yml -f ops/compose.prod.yml --profile prod --env-file .env.example config --services | grep -q '^web$'
    ! docker compose -f ops/compose.base.yml -f ops/compose.prod.yml --profile prod --env-file .env.example config | grep -q 'published: "8080"'
    docker compose -f ops/compose.base.yml -f ops/compose.prod.yml --profile prod --env-file .env.example config | grep -q 'PF_ENVIRONMENT: prod'
    docker compose -f ops/compose.base.yml -f ops/compose.prod.yml --profile prod --env-file .env.example config | grep -q 'memory: "2147483648"'

# Validate healthchecks everywhere (P0-088): every service except the
# one-shot bootstrap has a healthcheck (api/worker via their
# Dockerfiles), each inside the 120 s smoke budget, and the
# depends_on graph waits on healthy/completed services. Static only —
# it renders both profiles, it does not start containers (the live
# `up --wait` check waits for CI/E0.9's smoke, P0-090). Requires the
# docker compose plugin.
compose-health-check:
    python3 scripts/check_compose_health.py

# Validate compose env wiring (P0-089): every ${VAR} in every
# ops/*.yml is a .env.example key with a matching default, every
# secret-named env value is a ${...} interpolation (no literal
# secrets in yml), and $${VAR} shell escapes name a var the same
# service sets. Static only — it parses the files, it never starts
# a container.
compose-env-check:
    python3 scripts/check_compose_env.py

# Image size gate (P0-083, NFR-63; P0-084 worker): build the api and
# worker images and fail if either is over its ceiling (the check reads
# the uncompressed size, a conservative proxy for the compressed limit —
# see scripts/check_image_size.py). Api 150 MB is NFR-63; worker 250 MB
# is a Phase-0 ops guardrail (NFR-63 caps API images only — the worker
# ceiling comes from the parts estimate, see Dockerfile.worker). The
# 200 MB ceiling was retired 2026-11-14 (CI-FAIL-012): the ffmpeg stack
# measures ~150 MB, not ~45 MB, so 200 MB was unachievable — the worker
# is 200.9 MB with no bloat.
# Needs a working docker daemon: fails loudly here (DOCKER-001) and
# runs green in CI.
image-size-check:
    docker build -f Dockerfile.api -t detag-api:check .
    python3 scripts/check_image_size.py --image detag-api:check --max-mb 150
    docker build -f Dockerfile.worker -t detag-worker:check .
    python3 scripts/check_image_size.py --image detag-worker:check --max-mb 250

# Retention GC (P0-060, FR-J-09): dry-run by default — lists the
# bucket, reports expired artifacts + old orphans, deletes nothing.
# `cargo run -p detag-gc -- --execute` is the deleting run. Needs
# PF_DATABASE_URL and a reachable S3/MinIO; fails loudly without
# them (a GC that cannot read the DB must not run at all).
gc:
    cargo run -p detag-gc -- --dry-run

# Validate Grafana dashboards + provisioning (P0-030, NFR-62):
# JSON parses, uids unique, panels well-formed, every PromQL expr
# queries only series the code registers.
dashboards-check:
    python3 scripts/validate_dashboards.py

# Validate Prometheus config + alerts (P0-031, NFR-62): static
# validator (YAML, scrape jobs, rule completeness, PromQL
# allow-list) plus promtool check config/rules when promtool is
# available (download a Prometheus release tarball and put promtool
# on PATH, or use .scratch/tools/promtool). Absent promtool only
# warns — the static validator is the enforced gate.
prometheus-check:
    #!/usr/bin/env bash
    set -euo pipefail
    python3 scripts/validate_prometheus.py
    if command -v promtool >/dev/null 2>&1; then PROMTOOL=promtool;
    elif [ -x .scratch/tools/promtool ]; then PROMTOOL=.scratch/tools/promtool;
    else echo "prometheus-check: promtool not found (static checks only)"; exit 0; fi
    "$PROMTOOL" check config ops/prometheus/prometheus.yml
    "$PROMTOOL" check rules ops/prometheus/alerts.yml

# Regenerate the PF_* settings reference table (P0-024). The table is
# generated from .env.example (name + dev default) and the runbook env
# table (used-by); never edit docs/06-DELIVERY/04-config-reference.md
# by hand.
gen-config-table:
    python3 scripts/gen_config_table.py

# Fail if the committed settings table is stale (P0-024); runs in CI.
config-table-check:
    python3 scripts/gen_config_table.py --check

# Full gate incl. smoke (P0-090 landed it; docker-capable machines only —
# on this VM docker cannot run containers, DOCKER-001).
verify-full: verify smoke
