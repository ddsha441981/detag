# NIGHT-REPORT-2026-11-30 — 267th coordinator (P2-015 NMS + region merge)

## P2-015 — IMPLEMENTED, VERIFY ATTEMPT 2 RUNNING (not committed)

Research first per the owner's standing instruction — verified against the
actual kit sources, not the handoff alone: FR-D-04 (`detect_only` returns
a mask image + detection JSON — the merge decisions ride in that JSON) and
FR-D-06 (determinism — the merge order must be total). The "IoU threshold"
has NO number anywhere in the kit (quality policy §7 lists feather width,
dilation radius, tile size, blend strategy as tunable-with-ADR but never
mentions IoU) — this ticket CHOOSES it (ADR-0083): **0.5**. `region.rs`
supplies `area()` + `bbox()`; its `bbox()` doc explicitly anticipates this
ticket ("P2-015 may tighten it from the decoded runs") because the RLE bbox
is the loose full-mask rect by design. The tightening uses P2-012's
`decode_rle` (already fuzzed); no new dependency. No caller yet (detectors
E2.3, P2-016 tiles, P2-049 paste-back) — parse-only, the P2-003–P2-014
precedent.

Implemented (branch `phase-2`, HEAD b78d73c):
- `crates/engine/src/nms.rs` (NEW) + `lib.rs` (`pub mod nms;`): `iou`,
  `tight_bbox` (RLE foreground-extent box via `decode_rle`; `None` for an
  empty polygon / all-background mask), `region_iou`, `precedence`
  (Hint 0 < Template 1 < Text 2), `merge_regions` (greedy,
  precedence-ordered: precedence asc, confidence desc, area desc, input
  index asc — a total order, FR-D-06), `merge_region_set` (validates
  first, preserves schema version + dims), `MergeDecision { kept, merged,
  iou, winner_kind, loser_kind }` (serde), `NmsError` typed
  (`InvalidThreshold` / `InvalidRuns` / `InvalidSet`). Merge semantics
  (ADR-0083): IoU `>= threshold` AND `> 0.0` merges into the kept region
  with the highest IoU; the kept shape becomes the union bbox ONLY when
  the loser sticks out (a contained loser leaves the winner byte-for-byte);
  the winner's kind/confidence/`source_model` are unchanged; disjoint
  regions never merge even at threshold `0.0`.
- Config (P2-013/014 precedent): `PF_NMS_IOU_THRESHOLD`, `f32`, default
  0.5, boot rejects non-finite or outside `0.0..=1.0` — the first `f32`
  config field (figment deserializes it; the `field!` shape unchanged).
  Touched: `crates/core/src/config.rs` (field + default + env map +
  `from_settings` + validation + defaults-test assertion), `.env.example`,
  runbook env row, regenerated config table (`just gen-config-table`).
- `docs/09-STATE/DECISIONS.md`: ADR-0083 (COUNTS still marked
  `[TO FILL]` — fill from the verify totals after green).

Targeted proof (all before verify launch): `cargo test -p detag-engine
--lib nms` **21/21 green** (one test-design fix first: `contained_loser`
used a 3x3 loser inside an 11x11 polygon bbox, IoU 0.074 < 0.5 — corrected
to an 8x8 loser, IoU 64/121 ≈ 0.53); `cargo test -p detag-core --lib
config` **40/40 green**; `cargo fmt --check` CLEAN (after `cargo fmt`
fixed 2 spots); `cargo clippy --workspace --all-targets -- -D warnings`
green; `just env-check` OK (109/105/109); `just config-table-check` OK.

## Verify attempt log

- Attempt 1: launched 2026-11-29T22:39:43Z — DEAD by the **194th VM
  reset ~22:40 UTC** (log froze mid-clippy, 0 test-result lines,
  0 failed, no VERIFY1_EXIT; plain reset kill, NOT FLAKY-012).
  Files: `p2-015-verify1-launch.txt`, `p2-015-verify1.sh`,
  `p2-015-verify1.out`, `p2-015-verify1-runner.out`.
- Restore194: RESTORE194_START 22:41:03Z; the os-intent replay ran
  **45+ min** (longest replay yet — still matching pgrep at 23:21Z; no
  REPLAY_GONE line, the 45-min wait-loop cap fell through and the
  restore proceeded); APT_NEEDED (pg/redis/dav1d-dev all MISSING); apt
  update + install both exit 0; pg start, redis PONG, pf role CREATEDB,
  `just migrate` exit 0 (29 migrations); RESTORE194_END 23:35:33Z. No
  lock conflict with the replay (only the restore's apt-get update was
  running at the 23:31Z check). Script `p2-015-restore194.sh`, log
  `p2-015-restore194.log`. Wart: the script header carries one stale
  comment line from restore193 ("# reading, moved from launch sha
  c17cf6c1...") — cosmetic only; `set -u` + PATH export intact.
- Attempt 2: launched 2026-11-29T23:42:46Z from scratch (P1-056 rule),
  tree re-verified byte-identical to the attempt-1 launch file before
  launch. **RUNNING at this run's end: 31 test-result lines, 0 failed
  at 00:28Z, boot still 22:40 (the 194th).** Expected **1545 passed,
  0 failed, 159 test-result lines** (1524 + 21 new; the 1 config
  assertion rides inside the existing defaults test), green ~01:05Z.

## Final — adoption state for the 268th coordinator

- **Ticket status:** P2-015 implemented, NOT committed. Phase 2 still
  14/102, total 230/672, current ticket P2-015. No open S1 (re-verified
  by the 267th — ISSUES.md has no `status: open` line).
- **Running verify:** attempt 2, runner pid 9849 (`./p2-015-verify2.sh`),
  `just verify` pid 9851, waiter `p2-015-wait2.sh` pid 10014.
  Files: launch `p2-015-verify2-launch.txt`, runner
  `p2-015-verify2.sh`, log `p2-015-verify2.out`, runner-out
  `p2-015-verify2-runner.out` — **grep the RUNNER-OUT for
  `VERIFY2_EXIT`, not the `.out` log** (the 257th's WAIT BUG).
- **Adoption check (exact-match):** tracked diff sha
  `cd3993d0a5cf4011cbc2aed4bbadf8d31fa90468284e9b23b71ff28f3fb68af9`,
  new file `crates/engine/src/nms.rs` sha
  `380c933a078a6e63860634e3dc1bbf511c8620cc6e59e0b4d1c808a4c159b28a`
  — both matched the launch file exactly at 00:28Z (zero movement;
  the launch-file edit of the `22:4xZ` placeholder happened before
  launch and is recorded in the launch file itself). 6 tracked files
  modified + nms.rs NEW; no code file changed after launch.
- **Next steps:** (1) Adopt attempt 2 when green (re-sum totals from
  the log: expect 1545/0/159; re-verify the two shas). (2) Post-verify:
  drift checks green (openapi / route-table / config-table / env /
  sqlx-prepare / snapshots), `cargo deny check` green (plain; if
  `--all-features` fails with the libfuzzer-sys NCSA signature that is
  the known CI-FAIL-033 branch artifact, NOT a ticket defect — do not
  fix it in-tree), gitleaks clean on the tracked diff and on nms.rs
  separately, fill ADR-0083 (5)/(6) COUNTS from the verify totals.
  (3) One commit `feat(engine): P2-015 NMS + region merge (FR-D-04,
  FR-D-06)`, `just lint-commits` PASS. (4) Tick the P2-015 checkbox in
  `docs/07-PHASES/PHASE-2-removal-engine.md` + PROGRESS.md (current
  ticket → P2-016, Phase 2 15/102, total 231/672). (5) Merge phase-2
  into main (never push/fetch/rebase). (6) Add the 194th-reset outcome
  line to ISSUES.md ASSUMPTION-010 (not yet written — the 267th's run
  was cut by the cron execution timeout before the doc updates).
- **This run was cut:** the 267th's cron execution timed out at
  ~00:28Z mid-poll (its progress-wait exec was aborted); the verify
  and waiter keep running detached and are adoptable. Nothing was
  committed; no push/fetch/rebase was run.

## 268th coordinator (P2-015 verify attempts 3–4) — INTERIM, verify attempt 4 RUNNING

- **Adoption re-verified at 00:32Z:** tracked diff sha `cd3993d0a5cf4011cbc2aed4bbadf8d31fa90468284e9b23b71ff28f3fb68af9`, new file `crates/engine/src/nms.rs` sha `380c933a078a6e63860634e3dc1bbf511c8620cc6e59e0b4d1c808a4c159b28a` — both matched the attempt-2 launch file exactly (zero movement). No open S1 in ISSUES.md (only the schema line matches `status: open` literally).
- **Attempt 2 DEAD — FLAKY-012:** launched 2026-11-29T23:42:46Z, log froze at 34 test-result lines, 0 FAILED, tail "error: Recipe `test` was terminated on line 92 by signal 15" — teardown SIGTERM, NOT a test failure, NOT a reset (boot still Nov 29 22:40, the 194th; uptime 1h52m at discovery). Stale waiter p2-015-wait2.sh (pid 10014) killed 00:33Z — it would never see VERIFY2_EXIT.
- **Attempt 3 launched 00:34:22Z** (runner pid 40588, launch file `p2-015-verify3-launch.txt`, runner `p2-015-verify3.sh`, log `p2-015-verify3.out`, runner-out `p2-015-verify3-runner.out`). Services UP at launch (postgres accepting :5432, redis PONG, 29 migrations, 79G free).
- **Attempt 3 DEAD — the 195th VM reset ~00:42 UTC:** discovered 00:43:04Z (boot Nov 30 00:42, uptime 1 min). Log froze at 12 test-result lines, 0 FAILED, mid-`admin_plans` tests, no VERIFY3_EXIT; plain reset kill, NOT FLAKY-012. Full wipe again (no psql/redis-server, no /etc/redis, no /var/lib/postgresql); cargo + just + gitleaks survived in home. No os-intent replay running at discovery.
- **Restore195 DONE:** script `p2-015-restore195.sh`, log `p2-015-restore195.log`, RESTORE195_START 00:44:05Z, replay wait exited at once (none running), apt update exit 0, apt install exit 0 (redis-server, postgresql-16, libdav1d-dev), pg start, redis PONG, pf role CREATEDB, `just migrate` exit 0 (29 migrations), RESTORE195_END 00:54:33Z. NOTE: the restore script header carries a mangled stray line `set -u + PATH export MUST stay` (sed/python header-rewrite artifact) — harmless (no `set -e`, script ran to END); fix the header if the script is ever reused.
- **Attempt 4 launched 00:56:47Z** (runner pid 6222, launch file `p2-015-verify4-launch.txt`, runner `p2-015-verify4.sh`, log `p2-015-verify4.out`, runner-out `p2-015-verify4-runner.out`, waiter `p2-015-wait4.sh`). Tree re-verified before launch (both shas match attempt-2 launch exactly, zero movement). Services re-verified UP (postgres accepting, redis PONG, 29 migrations). Expected: 1545 passed, 0 failed, 159 test-result lines.
- **Progress at 01:09Z:** 13 test-result lines, 0 FAILED, boot still Nov 30 00:42 (uptime 27 min). Pace ~1 line/min — full verify may take ~2h+; this run may be cut by the cron execution timeout before green.
- **Progress at 01:23Z (268th ending its turn):** 20 test-result lines, 0 FAILED, boot still Nov 30 00:42 (uptime ~41 min), runner pid 6222 alive, `just verify` alive. Pace ~0.8 lines/min — ~139 lines left, ~3h to green at this pace; attempt 4 will NOT finish in the 268th's run. The 269th adopts attempt 4 (see below); do NOT relaunch unless attempt 4 is dead (reset / FLAKY-012 / real failure).
- **Final — adoption state for the 269th coordinator (if this run is cut):** P2-015 still IMPLEMENTED, NOT committed. HEAD b78d73c on phase-2. Adopt verify attempt 4: grep the RUNNER-OUT `p2-015-verify4-runner.out` for VERIFY4_EXIT (NOT the .out log — the 257th's WAIT BUG); re-sum totals from `p2-015-verify4.out` (expect 1545/0/159); re-verify the two shas above before adopting. If attempt 4 dies by reset/FLAKY-012, restore per ASSUMPTION-010 and re-launch from scratch as attempt 5 (P1-056 rule). Then: drift checks green, `cargo deny check` green (plain; `--all-features` libfuzzer-sys NCSA failure is the known CI-FAIL-033 branch artifact, NOT a ticket defect), gitleaks clean on the tracked diff and on nms.rs separately, fill ADR-0083 (5)/(6) COUNTS from the verify totals, one commit `feat(engine): P2-015 NMS + region merge (FR-D-04, FR-D-06)`, `just lint-commits` PASS, tick the P2-015 checkbox + PROGRESS.md (current ticket → P2-016, Phase 2 15/102, total 231/672), merge phase-2 into main (never push/fetch/rebase), add the 194th-reset outcome line to ISSUES.md ASSUMPTION-010 (still NOT written — the 267th's and 268th's runs were both cut before the doc updates). Nothing committed; no push/fetch/rebase run.

## 269th coordinator (P2-015 verify attempt 4 — adopted) — INTERIM, verify attempt 4 RUNNING

- **Adoption re-verified at 02:03Z:** tracked diff sha `cd3993d0a5cf4011cbc2aed4bbadf8d31fa90468284e9b23b71ff28f3fb68af9`, new file `crates/engine/src/nms.rs` sha `380c933a078a6e63860634e3dc1bbf511c8620cc6e59e0b4d1c808a4c159b28a` — both match the attempt-2/attempt-4 launch files exactly (zero movement). HEAD b78d73c on phase-2. No open S1 (driver re-verified this run).
- **Attempt 4 RUNNING at 02:03Z:** runner pid 6222 (`./p2-015-verify4.sh`), `just verify` pid 6225, cargo test pid 6267, all alive. Log `p2-015-verify4.out`: 57 test-result lines, 0 FAILED, tail in `reset_*` tests. Boot still Nov 30 00:42 (the 195th reset) — no new reset. No VERIFY4_EXIT in runner-out yet.
- **Pace:** 57 lines at ~02:04Z vs 20 at 01:23Z ≈ 0.9 lines/min — ~102 lines left, green ~04:00Z at this pace. Attempt 4 will likely NOT finish inside the 269th's run; the waiter keeps polling detached.
- **Waiter:** `p2-015-wait4.sh` was NOT running as a process at adoption (268th's foreground exec was cut); the 269th re-ran it in background. It greps the RUNNER-OUT for VERIFY4_EXIT (the 257th's WAIT BUG — never grep the .out log for the exit line).
- **Still pending (194th-reset outcome line):** the ISSUES.md ASSUMPTION-010 line for the 194th reset is STILL not written — the 267th's and 268th's runs were both cut before the doc updates. The 269th will write it when attempt 4 goes green (or at run end if cut).

## 269th coordinator (P2-015 DONE) — completion

- **Verify attempt 4 GREEN:** VERIFY4_EXIT=0 2026-11-30T02:51:31Z, **1545 passed, 0 failed, 159 test-result lines** (re-summed from `p2-015-verify4.out` by the 269th: `passed=1545 failed=0`; 0 FAILED lines; tail "verify OK: fmt + clippy + tests green"). Polls: 72 lines @02:19Z, 87 @02:34Z, 128 @02:50Z, 159 + VERIFY4_EXIT=0 @03:05Z. No new reset during attempt 4 (boot Nov 30 00:42, the 195th). Adoption re-verified exactly at green (both shas match launch, zero movement).
- **Post-verify drift checks GREEN** (`p2-015-drift.sh`, DRIFT_DONE 03:09:20Z): OPENAPI_EXIT=0, ROUTE_EXIT=0, CONFIG_EXIT=0, ENV_EXIT=0, SQLX_EXIT=0, SNAPSHOTS_EXIT=0, DENY_EXIT=0 (plain `cargo deny check`), GITLEAKS_DIFF_EXIT=0 (tracked diff as `p2-015.diff`), GITLEAKS_NEWFILE_EXIT=0 (`crates/engine/src/nms.rs` separately).
- **`cargo deny --all-features check` FAILS (exit 4) — known CI-FAIL-033 branch artifact, NOT a ticket defect:** libfuzzer-sys 0.4.13 `(MIT OR Apache-2.0) AND NCSA` via rav1e→ravif→image→imageproc; the NCSA allow-list lives on main's deny.toml and the phase-2→main merge preserves it. No in-tree fix (log `p2-015-drift-deny-allfeatures.out`).
- **ADR-0083 §(5)/(6) COUNTS filled** from the verify totals: 21 tests in `nms.rs` (20 unit + the 1000-case property test) + 1 core config assertion; attempt 4 green 1545/0/159.
- **ISSUES.md ASSUMPTION-010 staleness FIXED:** the 193rd, 194th AND 195th reset lines were all missing — all three now added (193rd killed P2-014 attempt 3, restore193 END 20:55:12Z; 194th killed P2-015 attempt 1, restore194 END 23:35:33Z; 195th killed P2-015 attempt 3, restore195 END 00:54:33Z; facts from the launch files + restore logs).
- **Commit (this run):** `feat(engine): P2-015 NMS + region merge (FR-D-04, FR-D-06)` (hash in the driver run report + `git log`), `just lint-commits` PASS. Phase-2 checkbox ticked, PROGRESS.md updated (current ticket → P2-016, Phase 2 15/102, total 231/672, E2.2 5/12), phase-2 merged into main (merge commit, never pushed). No open S1.
- **Next:** P2-016 Tile planner (spec: plan tiles ≤1024 covering mask bboxes with overlap + blend margins; adversarial layouts — corner masks, huge masks; AC: tile coverage == full mask). The 269th starts it after the merge; if this run is cut first, the 270th starts P2-016 from the phase file + ticket-runner prompt, research first, TDD where practical, full `just verify` per ticket.

## 269th coordinator (P2-016 Tile planner — verify attempt 1 RUNNING)

- **P2-015 DONE this run (269th):** verify attempt 4 GREEN (VERIFY4_EXIT=0 02:51:31Z, **1545 passed, 0 failed, 159 test-result lines**); drift checks green (openapi/route/config/env/sqlx/snapshots/deny-plain/gitleaks-diff/gitleaks-newfile all exit 0); `cargo deny --all-features check` fails ONLY on the known CI-FAIL-033 branch artifact (libfuzzer-sys NCSA — NOT a ticket defect, no in-tree fix); ADR-0083 §(5)/(6) COUNTS filled (21 nms.rs tests + 1 config assertion); the 193rd/194th/195th-reset lines were all missing from ISSUES.md ASSUMPTION-010 and are now added. Committed as **cd37140** (`feat(engine): P2-015 NMS + region merge (FR-D-04, FR-D-06)`, 11 files, +977/-6), `just lint-commits` PASS, merged phase-2 into main as **b8799ba** (clean, no conflicts; never pushed). Phase 2 15/102, total 231/672, E2.2 5/12.
- **P2-016 research (269th):** tech stack pins LaMa "tiled <= 1024 px with overlap blend"; quality policy §7 lists tile size tunable-with-ADR but never numbers it; FR-D-05 (LaMa tiled for large images). `PF_ENGINE_TILES_MAX` (default 1024) had NO documented semantics — this ticket PINS it as the max tile EDGE in px (ADR-0084; a count reading would never bind — an 8000 px image needs at most 81 tiles). Chosen: tile edge 1024, overlap 64 px (`PF_TILE_OVERLAP_PX`, new), blend margin 32 px (`PF_TILE_BLEND_MARGIN_PX`, new) — overlap is exactly twice the margin so each abutting tile gets a full blend ramp. Implemented in `crates/engine/src/tiles.rs` (NEW) + `lib.rs` + core config (2 new fields + validate: tile_size >= 1, overlap < tile_size, 2*blend_margin <= overlap) + `.env.example` + runbook row + regenerated config table + ADR-0084. No caller yet (LaMa E2.5 / P2-049 paste-back) — parse-only precedent.
- **196th VM reset ~03:28 UTC:** hit DURING the first P2-016 targeted proof (fmt had just FAILED exit 1 — formatting only, on tiles.rs struct literals; clippy finished; tiles/config tests never ran — no verify was running, so no attempt died; plain reset kill, NOT FLAKY-012). Boot Nov 30 03:28:16. FULL wipe (no psql/redis-server, no /etc/redis, no /var/lib/postgresql); cargo + just + gitleaks survived. Os-intent replay WAS running at discovery (pid 789). Restore196 DONE: script `p2-016-restore196.sh`, log `p2-016-restore196.log`, RESTORE196_START 03:30:23Z, REPLAY_GONE after 13 min, APT_NOT_NEEDED (replay restored the binaries), pg start, redis PONG, `pf` CREATEDB, `just migrate` 29 migrations, RESTORE196_MIGRATE_EXIT=0, RESTORE196_END 03:42:52Z. 196th-reset line added to ISSUES.md ASSUMPTION-010. Tree survived intact (tiles.rs 745 lines, mtime 03:24).
- **Targeted proof re-run from scratch (after restore196):** FMT_EXIT=0 (after `cargo fmt` on tiles.rs), CLIPPY_EXIT=0, tiles **16 passed, 0 failed**, core config **40 passed, 0 failed**, `just env-check` OK (111/107/111), `just config-table-check` OK. Log `p2-016-targeted2.out`.
- **Verify attempt 1 LAUNCHED 03:46:07Z** (runner pid 10734/10737, `just verify` + cargo test alive, waiter `p2-016-wait1.sh` re-launched with setsid after the first waiter died in the exec-session teardown). Files: launch `p2-016-verify1-launch.txt`, runner `p2-016-verify1.sh`, log `p2-016-verify1.out`, runner-out `p2-016-verify1-runner.out`, waiter `p2-016-wait1.sh` — grep the RUNNER-OUT for VERIFY1_EXIT (the 257th's WAIT BUG). Expected: **1561 passed, 0 failed, 159 test-result lines** (1545 + 16 new; the 2 config assertions ride inside the existing defaults test). Adoption check (exact-match): tracked diff sha `8fca4c9a989cab6307462abfb4146237cd86053ee39b11225d3bf3a024730232`, new file `crates/engine/src/tiles.rs` sha `5388c0b2e6543c335ae21c47f0f5a5ba9d72b89f5717349597048d4ef835776f` — both recorded in the launch file; re-verify before adopting. Services re-verified UP at launch (postgres accepting, redis PONG, 29 migrations). Boot still Nov 30 03:28 (the 196th).
- **Final — adoption state for the 270th coordinator (if this run is cut):** P2-016 IMPLEMENTED, NOT committed. HEAD cd37140 on phase-2. Adopt verify attempt 1 when green (re-sum totals from `p2-016-verify1.out`: expect 1561/0/159; re-verify the two shas above). If attempt 1 dies by reset/FLAKY-012, restore per ASSUMPTION-010 and re-launch from scratch as attempt 2 (P1-056 rule). Then: drift checks green, `cargo deny check` green (plain; `--all-features` libfuzzer-sys NCSA failure is the known CI-FAIL-033 branch artifact, NOT a ticket defect), gitleaks clean on the tracked diff and on tiles.rs separately, fill ADR-0084 §(7)/(8) COUNTS from the verify totals, one commit `feat(engine): P2-016 Tile planner (FR-D-05)`, `just lint-commits` PASS, tick the P2-016 checkbox + PROGRESS.md (current ticket → P2-017, Phase 2 16/102, total 232/672), merge phase-2 into main (never push/fetch/rebase), then start P2-017 Coordinate spaces. Nothing committed for P2-016 yet; no push/fetch/rebase run.

## 270th coordinator (P2-016 Tile planner — verify attempt 1 ADOPTED, waiting)

- **Adoption re-verified 04:05Z:** runner pid 10737 (`just verify`) + cargo test pid 10784 ALIVE; log `p2-016-verify1.out` progressing (6 test-result lines at adoption, 0 FAILED); waiter `p2-016-wait1.sh` re-launched by the 270th (background exec session proc_6e118ebe6e14, polls the RUNNER-OUT for VERIFY1_EXIT — the 257th's WAIT BUG). `crates/engine/src/tiles.rs` sha `5388c0b2e6543c335ae21c47f0f5a5ba9d72b89f5717349597048d4ef835776f` = launch sha EXACT. Tracked diff sha moved to `a99b1c61…` (was `8fca4c9a…`) — movement is DOC-ONLY: only the night report changed after launch (03:47:43, the 269th's own section); every code file predates launch (config.rs 03:30:48, tiles.rs 03:30:49, .env.example/runbook/config-table 03:25, lib.rs 03:24:47). Adoption VALID per the P1-094/P1-096 doc-only precedent; NO re-launch. HEAD cd37140 on phase-2, unchanged.
- **No open S1:** `grep 'status: open'` on ISSUES.md returns only the schema line — nothing to fix before the ticket. CI-FAIL-036 already fixed in the P2-013 commit.
- **Pending (this run):** when VERIFY1_EXIT=0, re-sum totals from `p2-016-verify1.out` (expect 1561/0/159), then drift checks + `cargo deny check` (plain) + gitleaks on diff and on tiles.rs, fill ADR-0084 COUNTS, one commit `feat(engine): P2-016 Tile planner (FR-D-05)`, `just lint-commits` PASS, tick P2-016 checkbox + PROGRESS.md (current ticket → P2-017, Phase 2 16/102, total 232/672), merge phase-2 into main (never push/fetch/rebase), then start P2-017 Coordinate spaces.
- **Adoption state for the 271st (if this run is cut):** P2-016 IMPLEMENTED, NOT committed. HEAD cd37140 on phase-2. Verify attempt 1 launched 03:46:07Z, runner `p2-016-verify1.sh`, log `p2-016-verify1.out`, runner-out `p2-016-verify1-runner.out` (grep THIS for VERIFY1_EXIT). tiles.rs sha `5388c0b2…` (exact); tracked diff sha now `a99b1c61…` (night-report doc movement only — re-verify; any CODE file movement after 03:46:07Z invalidates adoption, re-launch from scratch per P1-056). If attempt 1 dies by reset/FLAKY-012, restore per ASSUMPTION-010 and re-launch as attempt 2. Nothing committed for P2-016 yet; no push/fetch/rebase run.

- **197th VM reset ~05:18 UTC — verify attempt 1 DEAD:** the runtime restarted DURING the adopted `just verify` attempt 1 (launched 03:46:07Z; log froze at 125 test-result lines, 0 FAILED, no VERIFY1_EXIT; plain reset kill, NOT FLAKY-012). The 270th's waiter exec session was itself SIGTERM'd by the teardown — the verify was already dead by then (no `just verify`/cargo processes at discovery 05:18:59Z). Boot Nov 30 05:18 UTC (the 197th). FULL wipe again (no psql/redis-server, no /etc/redis, no /var/lib/postgresql); cargo + just + gitleaks survived in home. Os-intent replay running at discovery (pid 780). Restore197 launched detached with setsid (script `p2-016-restore197.sh`, log `p2-016-restore197.log`, RESTORE197_START 05:19:34Z) — waits out the replay, then apt reinstall if binaries gone, postgres + redis up, `pf` db, `just migrate` 29 migrations. 197th-reset line added to ISSUES.md ASSUMPTION-010 (END + migrate outcome to be filled when the restore completes). Tree survived intact (tiles.rs sha `5388c0b2…` = launch sha; tracked diff sha moved only by the 270th's night-report adoption note — doc-only). Attempt 1 is DEAD per the P1-056 rule; attempt 2 re-launches from scratch after the restore, with a fresh launch file recording HEAD + both shas.
- **Adoption state for the 271st (if this run is cut):** P2-016 IMPLEMENTED, NOT committed. HEAD cd37140 on phase-2. Verify attempt 1 DEAD (197th reset ~05:18 UTC, 125 lines, 0 failed). Restore197 running detached (`p2-016-restore197.sh`, log `p2-016-restore197.log`) — check for RESTORE197_END, then verify services UP (postgres accepting, redis PONG, `just migrate` 29 migrations) and re-launch verify as attempt 2 from scratch with a fresh launch file (HEAD + tracked diff sha + tiles.rs sha `5388c0b2…`). Then the usual post-green steps: drift checks, `cargo deny check` (plain), gitleaks on diff + tiles.rs, ADR-0084 COUNTS, one commit `feat(engine): P2-016 Tile planner (FR-D-05)`, `just lint-commits` PASS, tick P2-016 checkbox + PROGRESS.md (current ticket → P2-017, Phase 2 16/102, total 232/672), merge phase-2 into main (never push/fetch/rebase), then start P2-017. Nothing committed for P2-016 yet; no push/fetch/rebase run.

- **Restore197 DONE + verify attempt 2 LAUNCHED 05:23:06Z:** RESTORE197_END 05:21:42Z (REPLAY_GONE after 3 min, APT_NOT_NEEDED — replay restored the binaries, pg start, redis PONG, `pf` role CREATEDB, `just migrate` 29 migrations, MIGRATE_EXIT=0). Services re-verified UP at launch (postgres accepting, redis PONG, `just migrate` already up to date, `just env-check` OK 111/107/111). 197th-reset line in ISSUES.md ASSUMPTION-010 now complete (END + migrate outcome filled). Attempt 2 launched from scratch per the P1-056 rule (runner `p2-016-verify2.sh`, log `p2-016-verify2.out`, runner-out `p2-016-verify2-runner.out`, waiter `p2-016-wait2.sh`, launch `p2-016-verify2-launch.txt`): VERIFY2_START 05:23:06Z, `just verify` pid 7546 + cargo test alive. Launch shas — HEAD cd37140, tracked diff `ff260b3c2f9d4dcd8648f769876534b0c55533cef65d7181ebe67dddb330906e`, tiles.rs `5388c0b2e6543c335ae21c47f0f5a5ba9d72b89f5717349597048d4ef835776f` (= attempt-1 launch sha, exact). Expected: **1561 passed, 0 failed, 159 test-result lines**. Grep the RUNNER-OUT for VERIFY2_EXIT (257th's WAIT BUG).
- **Adoption state for the 271st (if this run is cut):** P2-016 IMPLEMENTED, NOT committed. HEAD cd37140 on phase-2. Verify attempt 2 RUNNING since 05:23:06Z (boot Nov 30 05:18, the 197th). Files: launch `p2-016-verify2-launch.txt`, runner `p2-016-verify2.sh`, log `p2-016-verify2.out`, runner-out `p2-016-verify2-runner.out` (grep THIS for VERIFY2_EXIT), waiter `p2-016-wait2.sh`. Launch shas: tracked diff `ff260b3c…`, tiles.rs `5388c0b2…` (exact). When green, re-sum totals from `p2-016-verify2.out` (expect 1561/0/159), then drift checks + `cargo deny check` (plain; `--all-features` libfuzzer-sys NCSA is the known CI-FAIL-033 branch artifact, NOT a ticket defect) + gitleaks on diff and on tiles.rs, fill ADR-0084 COUNTS, one commit `feat(engine): P2-016 Tile planner (FR-D-05)`, `just lint-commits` PASS, tick P2-016 checkbox + PROGRESS.md (current ticket → P2-017, Phase 2 16/102, total 232/672), merge phase-2 into main (never push/fetch/rebase), then start P2-017 Coordinate spaces. If attempt 2 dies by reset/FLAKY-012, restore per ASSUMPTION-010 and re-launch from scratch as attempt 3 (P1-056 rule). Nothing committed for P2-016 yet; no push/fetch/rebase run.

## 271st coordinator (P2-016 Tile planner — verify attempt 3 launched, then killed by the 198th reset)

- **Adoption re-verified 06:09Z:** tiles.rs sha `5388c0b2e6543c335ae21c47f0f5a5ba9d72b89f5717349597048d4ef835776f` = attempt-2 launch sha EXACT. Tracked diff sha now `ab7a2fe3b72bc7502d5ad60bfaa49ecd687026a680b827077ab334db4f235d64` (was `ff260b3c…` at launch) — movement is DOC-ONLY: only the night report changed after launch (05:23:29, the 270th's own section); every code file predates launch (config.rs 03:30:48, lib.rs 03:24:47, .env.example/runbook/config-table 03:25, ISSUES.md 05:22:33). Adoption VALID per the P1-094/P1-096 doc-only precedent. HEAD cd37140 on phase-2, unchanged. No open S1 (driver re-verified this run).
- **Attempt 2 DEAD (FLAKY-012 shape):** log froze at 53 test-result lines, 0 FAILED, no VERIFY2_EXIT; boot still Nov 30 05:18 (the 197th) and NO verify processes running at driver check — silent teardown, most likely the 270th's cancellation teardown, NOT a test failure, NOT a reset. Per the P1-056 rule the attempt re-runs from scratch as attempt 3.
- **Verify attempt 3 LAUNCHED 06:10:00Z** (runner `p2-016-verify3.sh`, log `p2-016-verify3.out`, runner-out `p2-016-verify3-runner.out`, waiter `p2-016-wait3.sh`, launch `p2-016-verify3-launch.txt`): VERIFY3_START 06:10:00Z, `just verify` pid 14047 + cargo test pid 14084 alive. Services re-verified UP at launch (postgres accepting on :5432, redis PONG, `just migrate` already up to date, 29 migrations). Launch shas — HEAD cd37140, tracked diff `ab7a2fe3…`, tiles.rs `5388c0b2…` (exact). Expected: **1561 passed, 0 failed, 159 test-result lines**. Polls: 9 lines @06:14, 13 @06:19, 15 @06:23, 20 @06:27, 24 @06:31, 29 @06:35, 34 @06:40, 40 @06:44, 47 @06:48, 49 @06:52, 56 @06:57, 61 @07:01, 66 @07:05, 73 @07:09, 80 @07:14, 86 @07:18 — 0 FAILED throughout. Grep the RUNNER-OUT for VERIFY3_EXIT (257th's WAIT BUG).
- **198th VM reset ~07:18 UTC — verify attempt 3 DEAD:** the runtime restarted DURING the adopted `just verify` attempt 3 (log froze at 86 test-result lines, 0 FAILED, no VERIFY3_EXIT, mid `support_suite` tests; plain reset kill, NOT FLAKY-012). The 271st's 25-min poll exec session was itself interrupted by the runtime restart (its final grep ran against a vanished cwd — a session artifact, NOT evidence of a wipe; the tree and logs survived intact). Boot Nov 30 07:18 UTC (the 198th), uptime 0 min at discovery 07:18:51Z. FULL wipe again (no psql/redis-server, no /etc/redis, no /var/lib/postgresql, no /usr/lib/postgresql; apt cache EMPTY, 0 debs); cargo + just + gitleaks survived in home; libdav1d7 1.4.1 survived (dpkg). NO os-intent replay running at discovery — full apt reinstall needed. Restore198 launched detached with setsid (script `p2-016-restore198.sh`, log `p2-016-restore198.log`, RESTORE198_START 07:19:22Z) — apt-get update + install redis-server postgresql-16 libdav1d-dev, pg start, setsid redis, recreate `pf` role/db, `just migrate` 29 migrations. Tree survived intact (tiles.rs sha `5388c0b2…` = launch sha; git status shows the same P2-016 tree). Attempt 3 is DEAD per the P1-056 rule; attempt 4 re-launches from scratch after the restore, with a fresh launch file recording HEAD + both shas.

- **Restore198 DONE + verify attempt 4 LAUNCHED 07:34:19Z:** RESTORE198_END 07:33:04Z (APT_UPDATE_EXIT=0, APT_INSTALL_EXIT=0 — redis-server + postgresql-16 + libdav1d-dev, full apt reinstall, no replay running, apt cache empty; PG_START_EXIT=0, REDIS_START_EXIT=0, `pf` role CREATEDB, `just migrate` 29 migrations, MIGRATE_EXIT=0). Services re-verified UP at launch (postgres accepting, redis PONG, `just migrate` already up to date). 198th-reset line added to ISSUES.md ASSUMPTION-010 (END + migrate outcome filled). Attempt 4 launched from scratch per the P1-056 rule (runner `p2-016-verify4.sh`, log `p2-016-verify4.out`, runner-out `p2-016-verify4-runner.out`, waiter `p2-016-wait4.sh`, launch `p2-016-verify4-launch.txt`): VERIFY4_START 07:34:19Z, `just verify` pid 6546 + cargo test alive. Launch shas — HEAD cd37140, tracked diff `36a31990…`, tiles.rs `5388c0b2…` (exact). Expected: **1561 passed, 0 failed, 159 test-result lines**. Grep the RUNNER-OUT for VERIFY4_EXIT (257th's WAIT BUG).
- **Adoption state for the 272nd (if this run is cut):** P2-016 IMPLEMENTED, NOT committed. HEAD cd37140 on phase-2. Verify attempt 4 RUNNING since 07:34:19Z (boot Nov 30 07:18, the 198th). Files: launch `p2-016-verify4-launch.txt`, runner `p2-016-verify4.sh`, log `p2-016-verify4.out`, runner-out `p2-016-verify4-runner.out` (grep THIS for VERIFY4_EXIT), waiter `p2-016-wait4.sh`. Launch shas: tracked diff `36a31990…`, tiles.rs `5388c0b2…` (exact). When green, re-sum totals from `p2-016-verify4.out` (expect 1561/0/159), then drift checks + `cargo deny check` (plain; `--all-features` libfuzzer-sys NCSA is the known CI-FAIL-033 branch artifact, NOT a ticket defect) + gitleaks on diff and on tiles.rs, fill ADR-0084 COUNTS, one commit `feat(engine): P2-016 Tile planner (FR-D-05)`, `just lint-commits` PASS, tick P2-016 checkbox + PROGRESS.md (current ticket → P2-017, Phase 2 16/102, total 232/672), merge phase-2 into main (never push/fetch/rebase), then start P2-017 Coordinate spaces. If attempt 4 dies by reset/FLAKY-012, restore per ASSUMPTION-010 and re-launch from scratch as attempt 5 (P1-056 rule). Nothing committed for P2-016 yet; no push/fetch/rebase run.

## 272nd coordinator (P2-016 Tile planner — verify attempt 4 ADOPTED + GREEN, P2-016 DONE)

- **Adoption re-verified 08:11Z:** `just verify` pid 6551 + cargo test alive; log `p2-016-verify4.out` at 46 test-result lines, 0 FAILED. `crates/engine/src/tiles.rs` sha `5388c0b2e6543c335ae21c47f0f5a5ba9d72b89f5717349597048d4ef835776f` = attempt-4 launch sha EXACT. Tracked diff sha moved to `5d9aef8c…` (was `36a31990…` at launch) — movement is DOC-ONLY: only ISSUES.md (198th-reset line, 07:35:03) and the night report changed after launch; every code file predates launch (config.rs 03:30:48, tiles.rs 03:30:49, lib.rs 03:24:47, .env.example/runbook/config-table 03:25). Adoption VALID per the P1-094/P1-096 doc-only precedent; NO re-launch. HEAD cd37140 on phase-2, unchanged. No open S1 (driver re-verified this run; `grep 'status: open'` returns only the schema line).
- **Waiter note:** the 271st's waiter `p2-016-wait4.sh` (pid 6547) was already running; the 272nd briefly started a second waiter (pid 12193) and killed it — one waiter only. Polls (9-min cadence): 46 @08:11 → 57 @08:21 → 68 @08:30 → 84 @08:39 → 125 @08:49 → 159 @08:58, 0 FAILED throughout, boot still Nov 30 07:18 (the 198th) — no reset during attempt 4.
- **Verify attempt 4 GREEN — VERIFY4_EXIT=0, VERIFY4_DONE 2026-11-30T08:55:34Z (~81 min):** re-summed from `p2-016-verify4.out`: **1561 passed, 0 failed, 159 test-result lines** (1545 + 16 new, exactly as expected). Drift checks green: openapi-check 0, route-table-check 0, config-table-check 0, env-check 0 (111/107/111), sqlx-prepare-check 0, snapshots-check 0. `cargo deny check` (plain) EXIT=0 (advisories/bans/licenses/sources ok); `cargo deny --all-features check` EXIT=4 — ONLY the known CI-FAIL-033 branch artifact (libfuzzer-sys NCSA), NOT a ticket defect, no in-tree fix. Gitleaks clean on the tracked diff (`/tmp/gitleaks-p2-016-diff.json`, 48.01 KB scanned, 0 leaks) and on tiles.rs separately (`/tmp/gitleaks-p2-016-tiles.json`, 30.41 KB, 0 leaks). ADR-0084 §(7)/(8) COUNTS filled from the verify totals (16 tiles.rs tests incl. the 1000-case property test + 2 core config assertions; 1561/0/159).
- **Commit (this run):** `feat(engine): P2-016 Tile planner (FR-D-05)` (hash in the driver run report + `git log`), `just lint-commits` PASS. Phase-2 checkbox ticked, PROGRESS.md updated (current ticket → P2-017, Phase 2 16/102, total 232/672, E2.2 6/12), phase-2 merged into main (merge commit, never pushed). No open S1.
- **Next:** P2-017 Coordinate spaces (spec: explicit space types — original, decoded, tile — with From conversions + clamp helpers; prevents off-by-scale bugs; AC: conversion unit tests green). The 272nd starts it after the merge; if this run is cut first, the 273rd starts P2-017 from the phase file + ticket-runner prompt, research first, TDD where practical, full `just verify` per ticket.
- **Adoption state for the 273rd (if this run is cut):** P2-016 DONE and committed (see commit above). HEAD is the P2-016 commit on phase-2, merged into main. P2-017 NOT yet started — no code, no verify running. Start P2-017 with research first (coordinate-space precedents: how P2-015's `BoundingBox`/`Region` and P2-016's `Tile`/`TilePlan` express image-space rects; what "original / decoded / tile" must convert between and where clamping belongs). Nothing committed for P2-017 yet; no push/fetch/rebase run.
