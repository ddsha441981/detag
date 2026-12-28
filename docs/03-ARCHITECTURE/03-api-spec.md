# API Spec v1 (canonical)

Conventions first; endpoint tables are the contract. OpenAPI is generated from code (utoipa) — this file is the source of truth the code must match.

## Conventions

- Base: `/v1`. JSON bodies. Timestamps ISO-8601 UTC. IDs: UUIDv7 strings.
- Auth: `Authorization: Bearer <jwt>` (web + API keys: `Bearer pf_live_...`), or web session cookie (httpOnly refresh + in-memory access).
- Errors: RFC 7807 `application/problem+json`:
  ```json
  { "type": "https://docs.pureframe.dev/errors/PF-2001", "title": "unsupported_media_type",
    "status": 415, "code": "PF-2001", "detail": "magic bytes indicate SVG; SVG is not accepted",
    "request_id": "01J..." }
  ```
- Validation failures are 422 `PF-2002` (`validation_failed`) with
  `field_errors` — one entry per failed field, in request order:
  ```json
  { "type": "https://docs.pureframe.dev/errors/PF-2002", "title": "validation_failed",
    "status": 422, "code": "PF-2002", "detail": "the request failed validation",
    "field_errors": [{ "field": "email", "code": "invalid_email",
      "message": "must be a valid email address" }] }
  ```
  `field_errors` is present only on validation rejections — and
  on hint rejections (400 `PF-2008`, P2-093, the one 400 that
  carries them, so the web console can highlight the exact
  hint field); every other error body carries exactly the
  RFC 7807 fields above.
  Messages are generic (they never echo the offending value), so
  the list is safe in production. Rules live in `detag-validator`
  (email shape, filename sanitize, public-only URL); handlers take
  `ValidatedJson<T>` (see `04-ENGINEERING/04-adding-an-endpoint.md`).
- Error code ranges: PF-1xxx auth/session, PF-2xxx upload/media, PF-3xxx quota/billing, PF-4xxx engine/quality/compliance, PF-5xxx system.
- Rate limits: headers `X-RateLimit-Limit` (burst), `-Remaining`, `-Reset` (unix time when one token is available again). Overage = 429 + problem+json (PF-3007) + `Retry-After` (seconds until one token). The trio on a denial names the DENYING bucket — the middleware stamps its IP numbers on allowed responses only and never overwrites a service denial's trio (P1-020). Scopes (P0-103): per-IP and per-route (`METHOD:/v1/<segment>`) token buckets; per-account login (`login_account`, P1-003) + per-IP login (`login-ip`, P1-020) + per-email register (`register-email`, P1-020) + per-account reset (`reset-account`, P1-020 — the bucket exists, the reset flow P1-025 wires the check) are service buckets with their own key segments (one bucket, one key — two buckets never share a Redis key, P1-020). Per-API-key scope (P1-037, FR-A-06): the extractor spends one token from the verified key's tier bucket — `default` 60 burst / 60 per min, `high` 600 / 600 (`PF_API_KEY_RATE_LIMIT_*`); the bucket is keyed by the key UUID (never the display prefix — two keys can share a 4-char prefix); a denial carries the KEY bucket's trio + `Retry-After`, and repeated trips write one `api_key.rate_limit_tripped` audit row per key per hour (threshold 5 in a 3600 s window). An allowed key response still carries the IP trio — the key bucket's remaining is visible on the denial, not on every 200. Health/meta routes are exempt. Defaults: IP 120 burst / 120 per min, route 600 burst / 600 per min, login-account 10 / 1, login-IP 20 / 10, register-email 5 / 1, reset-account 10 / 1, api-key default 60 / 60, api-key high 600 / 600 (`PF_RATE_LIMIT_*`, `PF_API_KEY_RATE_LIMIT_*`).
- Body caps per route class (P0-104): auth + meta 64 KiB, jobs + admin 1 MiB, billing (webhooks) 256 KiB; over-cap = 413 + problem+json (PF-2003). Uploads are exempt — bytes never transit the api (presigned S3 PUTs).
- Dimension caps at job-create (P0-104, FR-U-04): each side at most 8000 px, total at most 64 MP; over-cap = 413 + problem+json (PF-2005). The job-create handler checks the upload row's probed dimensions before queuing any work (Phase 2 hook; the guard lives in `detag-core::media::validate_dimensions`).
- Idempotency: `Idempotency-Key` header honored on `POST /v1/jobs`, `POST /v1/uploads`, payment endpoints (24 h window).
- Pagination: cursor-based — `?limit=&cursor=`, response `{"items": [...], "next_cursor": "..."}`.
- Quota headers on job-creating routes: `X-Quota-Images-Remaining`, `X-Quota-Video-Seconds-Remaining`. Quota pre-check (P1-051, FR-P-02 / FR-P-06): `POST /v1/jobs` gates on the plan's daily images / video-seconds and the concurrency slot before the 501 stub — a request naming an `upload_id` is decided from the durable snapshot (`effective_plan` + `quota_snapshot_for_plan`, the same two sources as `/v1/me`, so the decision agrees with the profile snapshot by construction); image needs 1 remaining (`PF-3001`), video needs the P1-050 estimate — at least 1 video-second even for an unknown duration — against the remaining video-seconds (`PF-3002`), `running >= plan.concurrency` is `PF-3008` (ADR-0026 — PF-3005 is the system-wide queue signal, not a per-user plan cap). Check order is quota dimensions first, then concurrency. Every denial is 429 problem+json with the upgrade hint in the detail (`...; upgrade your plan for more`) and the `X-Quota-*` headers; an allowed request reaches the stub's 501 with the same headers. P1-094 (FR-C-01): an allowed request still needs the ownership attestation — the gate (`detag_core::attestation::require_for_upload`) requires the caller's attestation row for the upload, and without one the create is 403 `PF-4001` (problem+json, with the `X-Quota-*` headers); check order is quota first, then attestation, and a request with no body or no `upload_id` names no upload to attest for and reaches the stub untouched (ASSUMPTION-055, ADR-0057). A missing or foreign `upload_id` is 404 `PF-2010` (the P1-045 IDOR rule). No body — empty with or without a JSON content-type (the matrix probe sends an empty body with `application/json`; the handler reads raw bytes so both shapes reach the stub) — or no `upload_id`, reaches the stub untouched with no quota headers. A non-empty body that is not valid JSON is 422 `PF-2002`. The check records nothing and acquires no slot (job creation is still the 501 stub — ASSUMPTION-017); the atomic check-and-record lands with real job creation in Phase 2, the crash-safe slot acquire/release is P1-053's. P1-052: every job-creating response carries the `X-Quota-*` headers — the no-body / no-`upload_id` create path too, and `POST /v1/jobs/{id}/retry` (the caller's snapshot; the retry handler reads no job row, so an unknown id still 501s — the 404 ownership proof lands with the real retry handler in Phase 2, ASSUMPTION-018). `POST /v1/admin/jobs/{id}/reprocess` carries none: the quota subject is the job owner, not the admin (ASSUMPTION-018). The UI contract is `docs/06-DELIVERY/08-quota-ui-contract.md`. P1-053: the crash-safe slot acquire/release is `detag_core::slots::SlotPool` — Redis sorted set `pf:slots:{user}`, member = job id, score = lease-expiry epoch-ms, 1 h lease (ASSUMPTION-019), renewed by the worker heartbeat, reclaimed by TTL or the `recover` sweep (leak recovery tested); no production caller yet — Phase 2 intake wires acquire at job create and release at completion, and the P1-051 pre-check stays DB-count-based until then. P1-054: every quota denial (PF-3001/3002/3008) carries `upgrade_url` = `{PF_PUBLIC_BASE_URL}/plans` in the problem body, so the client links the plan matrix without hardcoding a host; no other error carries it. A denial creates no job row, records no usage, acquires no slot, and enqueues nothing — the overage policy is `docs/06-DELIVERY/09-overage-policy.md`. P1-055: the plan's feature flags are checked by the services (`Entitlements::grants` in core, `require_feature` in `services/entitlements.rs` — the same effective plan the snapshot reads, so the gate and the snapshot cannot disagree). Gated today: `POST /v1/api-keys` (`api_keys` — Free is 403 `PF-3003`, Pro/Business 201; validation runs first, so a malformed request is still 422, and a denied create mints no row and writes no audit row) and `POST /v1/webhook-endpoints` (`webhooks` — Free is 403 `PF-3003`, an entitled caller reaches the 501 stub; a key caller passes the gate to the stub, since the verified key carries no owner id and the key could only be minted by an entitled owner). `batch` and `priority_lane` have no call site yet — no batch endpoint exists and job create is still the stub — their mapping is proven by the `grants()` unit tests and their call sites land with the batch endpoint and the Phase 2 intake (ASSUMPTION-021). A 403 `PF-3003` carries the upgrade hint in the detail only — the `upgrade_url` link stays quota-denials-only (ASSUMPTION-020).

## Endpoints

### Health & meta
| Method | Path | Auth | Notes |
| --- | --- | --- | --- |
| GET | `/healthz` | none | liveness |
| GET | `/readyz` | none | readiness: db, redis, storage, models |
| GET | `/metrics` | internal network | Prometheus (not exposed publicly) |

### Auth
| Method | Path | Auth | Body → Response |
| --- | --- | --- | --- |
| POST | `/v1/auth/register` | none | email, password, accept_tos_version, accept_aup_version → 201 user + verification email sent |
| POST | `/v1/auth/verify-email` | none | token → 204 |
| POST | `/v1/auth/resend-verification` | none | email → always 204 (no enumeration) |
| POST | `/v1/auth/confirm-email-change` | none | token → 204 (swap to pending address; P1-006 — not in the original spec, same as resend) |

Verify behavior (P1-002, FR-A-01): the token is a 32-byte
random string, base64url-encoded (43 characters), valid 24
hours, single-use, stored as its sha256 only — the raw token
exists only in the outbox payload (`{user_id, token}`) and
in the email itself. Consuming is one atomic
`UPDATE ... SET used_at = now() WHERE ... AND used_at IS NULL
AND expires_at > now()` (the database decides single-use,
not the app): unknown or already-used token → 401 `PF-1010`
`invalid_token`; expired token → 401 `PF-1011`
`expired_token`. Success sets `email_verified_at` and audits
`verify-email.success` in the same transaction. Minting a
token deletes the user's previous unused tokens — one live
token per user, so a resend invalidates the earlier link.
Resend: at most 3 tokens minted per user per hour (counted
from `email_outbox` rows for the user + template, not from
token rows — minting deletes token history, so the token table
cannot count it; P1-002); unknown email,
already-verified user, and over-limit resend all answer 204
with no mail (no enumeration, mirroring forgot-password),
audited as `verify-email.resend` only when a mail is actually
queued. Send caps are a second, drain-side backstop (P1-031):
the drain sends at most 3 verification mails (`verify-email`
+ `email-change-verify`) and 3 password-reset mails to one
recipient address per hour, and no marketing mail at all
(cap 0) — counting sent outbox rows for the recipient hash +
class in the last hour; a 4th mail is parked (dropped, not
retried) and the trip is written to the abuse audit log
(`email.rate_limit_tripped`). Transactional alerts
(`lockout-notice`, `new-login-digest`, …) are never capped.
Unverified users cannot create jobs: the job-create
handler calls the `require_verified` guard first — `PF-1009`
`email_not_verified`, 403. (Note: `POST
/v1/auth/resend-verification` is not in the original spec —
the spec says "resend rate-limited (3/hour)" but names no
route; P1-002 added it.)

Login behavior (P1-003, FR-A-01): `POST /v1/auth/login`
takes email + password and returns 200 `{access_token,
token_type: "Bearer", expires_in: 900}` plus the
`detag_refresh` cookie (`HttpOnly; Secure; SameSite=Lax;
Path=/v1/auth; Max-Age=2592000` — 30d, matching the session
row). The access token is an HS256 JWT, 15 min, with the
locked P1-013 claims shape: `sub` = user id, `role` = user
role, `ver` = 1, `jti` = one UUID per issuance,
`iss` = `"detag"`, `aud` = `"detag-api"`, `exp` / `iat` =
unix seconds, `impersonator_id` only on an impersonation
token (P1-010); the JOSE header carries `kid` = the first 16
hex chars of the signing secret's sha256. The verifier
enforces `iss` + `aud` (wrong value → 401 `PF-1010`),
`ver` = 1, and a `kid` that matches this secret (a foreign
`kid` → 401 `PF-1010`); a token issued before P1-013
(`{sub, role, exp, iat}` only, no `kid`) still verifies —
the new fields default on decode. The refresh token is a 32-byte
random string, stored as its sha256 only, one session row
per login with a fresh `family_id` and device `{ua,
ip_hash}` (the user-agent + the sha256 of the socket IP).
No enumeration: unknown email and wrong password answer the
same 401 `PF-1001` with the taxonomy's static detail — the
bodies are byte-identical. Constant-time verify: an unknown
email still costs one Argon2id verify, against the state's
precomputed dummy hash (one hash at boot, same params). A
malformed stored hash is a 500, never "wrong password".
Login does NOT require a verified email — verification gates
job creation (PF-1009), not authentication. Login DOES block
a suspended account (P1-008): after a correct password the
service returns 403 `PF-1003` (`account_suspended`) and
audits `login.failure` with reason `suspended` (internal
only, no lockout counter recorded — the account is already
out). A wrong password is still the generic 401, so probing
an address learns nothing about whether it is suspended. A
suspended user who is ALSO locked gets the 423 first (the
lockout check runs before the password verify). A login
cancels a pending deletion (P1-007) — the grace ends in the
same transaction as the new session — UNLESS the deletion
was admin-initiated (P1-091): a terminated account's login
is 403 `PF-1004` (`account_terminated`) after a correct
password and audits `login.failure` with reason
`terminated`, so a termination cannot be undone by signing
in; a wrong password is still the generic 401. Rate limits:
per-IP via the middleware bucket (P0-103) + per-account via
the `login_account` bucket (10 burst / 1 per min,
`PF_RATE_LIMIT_LOGIN_ACCOUNT_*`, keyed by the sha256 of the
normalized email) + per-IP via the `login_ip` bucket (P1-020:
20 burst / 10 per min, `PF_RATE_LIMIT_LOGIN_IP_*`, keyed by
the sha256 of the client IP — bounds credential-stuffing runs
from one IP against many accounts), checked in that order
AFTER the lockout check (P1-020: the lockout is checked
first, so a locked login answers 423 and never spends a
bucket token — a 429 must not mask the 423) and BEFORE the
password verify — a denial is 429 `PF-3007` with
`Retry-After` and the denying bucket's trio. Redis down fails
open (warn logged, P0-103); the durable lockout is P1-004.
Lockout (P1-004, FR-A-01): `login_attempt_counters` is the
durable lockout of record — one row per (scope, key), scope
`account` (sha256 of the normalized email) or `ip` (sha256
of the client IP, the same XFF-first identity the rate
limiter uses). Five failures inside a 15-minute window lock
the account AND the IP: the first lock is 60 s, then the
duration doubles per further failure (120, 240, 480, 960,
1920), capped at 3600 s. The lock is checked BEFORE the
password verify — a locked login is 423 `PF-1008`
`account_locked` with `Retry-After` (the later of the
account and IP locks) and is NOT recorded, so hammering a
locked account cannot extend the lock (the race window is
real: attempts that passed the check before the lock was set
still record, and extend it — they were genuine attempts).
Failures record in one transaction: both counters (atomic
`SELECT ... FOR UPDATE`, so concurrent failures serialize
and no increment is lost) + the `login.failure` audit. On
the first lock the notification mail is queued in the outbox
(template `lockout-notice`, payload `{user_id}`, recipient
as sha256 only) + `login.locked` is audited — once per lock
episode; extensions do not re-notify. A success resets both
counters (the reset is in the session transaction); a
password reset clears the account counter (the hook exists —
the reset-password ticket wires the call); registering an
email clears any counter the address accumulated before it
existed (an attacker cannot pre-lock an address the owner
registers later). The counters live in Postgres, not Redis —
a Redis flush never silently unlocks an account under
attack. The IP counter is skipped when the client is
`"unknown"` (no IP identity to lock — oneshot tests).
Audit: `login.attempt` (anonymous, email hash) +
`login.success` (in the session transaction) +
`login.failure` (anonymous, email hash + `reason`:
`unknown_email` / `wrong_password` — internal only) +
`login.locked` (on the first lock, with `locked_until`).

Refresh rotation (P1-014, FR-A-01): `POST /v1/auth/refresh`
takes no body — the refresh token comes from the
`detag_refresh` cookie only (a client that lost the cookie
logs in again). Presenting a live refresh token mints a new
access token (15 min, the same `LoginResponse` shape) + a
new refresh token in the SAME family, sets the new cookie
(same attrs as login), and marks the old row replaced
(`revoked_at` + `replaced_by` = the new row's id) — one
transaction (new session row + replacement mark +
`session.refreshed` audit). The new session row carries
this request's device (`{ua, ip_hash}`) and a fresh 30-day
expiry. **Reuse:** presenting an already-replaced token is
401 `PF-1007` (`RefreshReuse`) — the whole family is
revoked, a `session.refresh_reused` audit is written
(`after` carries `{family_id, sessions_revoked}`), and a
security email is queued (`refresh-reuse-alert`, payload
`{user_id}` — the mailer does not exist yet, the outbox row
is the queue). A rotated row carries BOTH marks; a merely
revoked row (suspend, logout, family revocation) carries
`revoked_at` only — that difference is what distinguishes
reuse (PF-1007) from a dead token. A dead token — unknown
hash, revoked row, expired session — is the generic 401
`PF-1001` (the hash lookup must not distinguish "never
existed" from "dead"). Two concurrent presents of the same
token race: the replacement mark is conditional
(`replaced_by IS NULL`), so the loser runs the reuse path
instead of minting a second live session in the family. An
impersonation token can never refresh (no session row
behind it — the hash lookup fails with the generic 401). A
suspended user's token cannot refresh either (the suspend
revoked every session — no separate suspended check is
needed). The refresh token itself is never stored — only
its sha256 lives in the session row.

Logout (P1-017, FR-A-01): `POST /v1/auth/logout` revokes
the session behind the `detag_refresh` cookie — the
presented session — and clears the cookie (`Set-Cookie:
detag_refresh=; ...; Max-Age=0`). No cookie, or an unknown
hash → the generic 401 `PF-1001` (the lookup must not say
whether the session existed). A second logout of the same
session is a no-op 204 (no second audit — P1-008's
idempotent-no-op convention). A Bearer token alone cannot
log one session out: the access token carries no session
identity (its `jti` is per-issuance, not linked to a session
row) — that is why the logout row says "cookie", not "any".
`POST /v1/auth/logout-all` revokes EVERY session of the
user: the caller is the Bearer `AuthContext` (the access
token identifies the user, not the session, so the only safe
scope is every session), one transaction (revoke-all + the
`session.logged_out_all` audit with `after:
{sessions_revoked}` — the count is the sessions THIS call
revoked; a session the rotation already revoked is not
counted twice). A cookie-only caller gets 401 `PF-1001`
(the extractor rejects a bare cookie — P1-016): the web
client sends both, an API client sends the Bearer, and a
caller with only the cookie uses `/logout` for the single
session. Both logouts audit (`session.logged_out` with
`after: {session_id}`; `session.logged_out_all` with the
count) — no audit when nothing was revoked. A revoked
refresh token cannot rotate (the refresh service answers
the generic 401 `PF-1001` for a revoked row); a replaced
token presented after logout-all is still a reuse detection
(401 `PF-1007` — the row still carries `replaced_by`, and
logout-all does not erase the rotation history). The access
token already issued stays valid until it expires (≤ 15
min — the documented residual window: logout revokes the
SESSION, not the stateless token) — EXCEPT the token
presented to logout-all itself: logout-all denylists its
`jti` (P1-021), so that one token dies immediately; the
single logout (cookie-only, no token in hand) cannot do
the same, and its residual window stands.

Token revocation (P1-021, FR-A-01): a live access token can
die before its 15-minute expiry through two mechanisms, and
the extractor consults both on every authenticated request:
- the epoch (`users.revoked_before`, NULL = never revoked):
a token whose `iat` is at or before the epoch's second is
dead (`iat <= revoked_before.timestamp()`). The comparison
is `<=`, not `<`: `iat` is whole seconds while the epoch is
microsecond-precise, so a token minted in the same second
as the bump (before OR after it) shares the bump's second
— strict `<` against the floored second has a one-second
hole there (a pre-change token in that second survives;
caught by the revocation tests). A post-change token
minted in the same second is denied too and self-heals via
refresh (its refresh token is still valid; the next mint
lands in a later second). The epoch costs zero extra
queries (the column rides the user row the extractor
already loads). Only a password change bumps it — the
bump is in the same transaction as the session revocation
(P1-018's service), so the epoch and the revoked sessions
commit or roll back together and can never diverge.
- the jti denylist (Redis `pf:revocation:jti:{jti}` →
`"1"`, TTL = the token's remaining life, clamped to
[1, 900] s): a listed `jti` is dead. The only writer today
is `POST /v1/auth/logout-all`, which denylists the
PRESENTED token's `jti` (re-verified in the handler to read
its `jti` + `exp`); other devices' tokens live until
expiry — their jtis are unknown, and logout-all does NOT
bump the epoch (the spec names password-change as the
bumper; a logout-all epoch bump would kill every
outstanding access token and belongs to P1-022/P1-024 or
an owner decision). A token without a `jti` (pre-P1-013
legacy) skips the denylist check — the epoch still covers
it via `iat`. A Redis error on the READ fails OPEN (warn
logged — the P0-103 rule): the epoch is the durable
backstop, the denylist is the fast path; a Redis error on
the WRITE at logout-all is the same (warn + continue —
the sessions are already revoked, so no NEW token can be
minted; only the presented token's immediate death is
lost). Both rejections are 401 `PF-1010` — a revoked token
is indistinguishable from a forged one.
Perf (measured 13 Nov 2026, local Redis on this VM, 200
sequential calls): the denylist GET is mean ~127 µs, p50
~114 µs, p99 ~378 µs (miss: p50 ~111 µs, p99 ~500 µs) —
one GET adds ~0.1–0.5 ms to an authenticated request,
negligible next to the Postgres user lookup the extractor
already does; the p99 is unaffected in any meaningful
sense. The epoch check adds no query at all.

Revoke on password change (P1-018, FR-A-01): when the
password changes, every live session except the current
one is revoked (`sessions::revoke_all_except` — one
statement, `revoked_at` where NULL and `id <> keep`, the
count is the sessions THIS call revoked; a session the
rotation already revoked is not counted twice), audited
once as `session.revoked_on_password_change` (`after:
{sessions_revoked, kept_session_id}` — no audit when
nothing was revoked), and the digest mail is queued
(template `new-login-digest`, payload `{user_id,
sessions_revoked}` — the mailer renders "your password
changed; N other sessions were signed out" + the
recent-login list from the session rows at render time;
the rows are revoked, not deleted, so they are still
there to read). The mail is queued on EVERY password
change, even when nothing was revoked — it notifies about
the CHANGE, while the audit records the REVOCATION (two
different events). The "current" session is the one
behind the presented refresh cookie (read the way the
logout handler reads it), so the user is not signed out
of the device they are holding. The reset case passes no
current session — a reset happens logged-out, so every
session is revoked. The same call ALSO bumps the
revocation epoch (`users.revoked_before = now()`, P1-021)
in the same transaction — a password change kills the
access tokens, not just the sessions: every token issued
before the change dies at the extractor (`iat <= epoch`),
and the bump happens even when nothing was revoked (an
orphaned access token — its session already revoked, the
token still inside its 15 minutes — dies with it). The
mechanism is the shared service
`services::password::revoke_sessions_on_password_change`;
the reset flow (P1-025) calls it when it lands — the
forgot-password ticket landed the call (below) — and no
change-password route exists yet (when it lands it calls
the same service with the current session from the
presented cookie) — the same land-early pattern as
P1-004's lockout `reset`.

Forgot / reset password (P1-025, FR-A-01):
`POST /v1/auth/forgot-password` (`{email}`) is ALWAYS 204
— a known email, an unknown email, and an already-… all
answer 204 with an empty body; only the rate-limit 429
and a 500 vary the response. No enumeration, by
construction: the per-account reset bucket (`reset-account`,
10 burst / 1 per min, P1-020) is spent BEFORE the lookup,
keyed by the sha256 of the normalized email, so it trips
identically for known and unknown addresses, and a denied
request does no work at all; a Redis error fails OPEN
(P0-103). A known email mints a reset token (below) +
queues the reset mail (template `password-reset`, payload
`{user_id, token}`) + audits `password.reset_requested`
(actor None — the request is anonymous — target the
user, `after: {email_hash}`); an unknown email audits
the same action with only the email hash and mints
nothing. `POST /v1/auth/reset-password`
(`{token, new_password}`) consumes the token and sets
the new password: unknown / used / wrong-purpose token →
401 `PF-1010`; expired token → 401 `PF-1011`; success is
204. The token is single-use (the consume is atomic:
`used_at IS NULL AND expires_at > now()`), 30 minutes,
hashed (sha256 — the raw token lives only in the outbox
payload + the email), purpose `password_reset` (the
migration CHECK admits it; a registration or email-change
token is `InvalidToken` here and is NOT consumed, so it
still works for its own flow afterwards). One live token
per user (the P1-006 rule, applied across purposes):
minting a reset token deletes the user's previous UNUSED
tokens — a live verification or email-change token dies
with it; the pending intent survives (it lives on the
user row). On success the password is re-hashed with the
current Argon2 params, the lockout counter for the
account is cleared (P1-004's hook — a reset un-locks the
account), and EVERY session is revoked via the shared
service (the reset case: no current session — a reset
happens logged-out, so every session is revoked) — which
also bumps the revocation epoch, so pre-reset access
tokens die at the extractor, and queues the
`new-login-digest` mail. Two transactions, on purpose:
the token consume + password write + counter reset
commit together FIRST (a consumed token with an unchanged
password — or a changed password with a live token —
cannot exist); the session revocation runs second, in its
own transaction. If the revocation fails, the password is
already changed and the handler answers 500 — the caller
requests a fresh reset token (the forgot flow still
works; the account is not locked). The new password is
min 12 chars (the P1-001 rule; strength + blocklist land
with P1-026). The reset works for an unverified user (the
login gate is not the verification gate).

Session listing (P1-019, FR-A-01): `GET /v1/me/sessions`
lists the user's LIVE sessions (not revoked, not expired),
newest first — each item is `{id, device, ip_hash,
created_at, last_seen, expires_at}`. The `device` is the
parsed User-Agent label (`"Chrome on macOS"` — a small
heuristic table in `detag_core::user_agent`, never the raw
UA string); `ip_hash` is the sha256 of the client IP at
login (a hash, not PII); `last_seen` is the last time the
session was presented (NULL for rows created before the
P1-019 migration — no activity was recorded for them).
There is NO "current" flag: the access token carries no
session identity (P1-017's logout has the same
limitation), so the handler cannot know which row the
caller is — the user tells sessions apart by device +
created + last_seen. `last_seen` advances on refresh
presentation, throttled to one write per session per 5
minutes (`LAST_SEEN_THROTTLE_SECS`, a product-policy
constant — a normal refresh cycle is every 15 minutes, so
every normal refresh still records while a burst of
presents cannot cause a write per present). The touch runs
inside the rotation transaction, on the PRESENTED row
(the new row is created with `last_seen = now()` anyway);
a throttled-out touch is not an error. `DELETE
/v1/me/sessions/{id}` revokes one session (audited
`session.revoked`, `after: {session_id}`); unknown id, or
an id belonging to another user → 404 `PF-2010` (no
enumeration); already revoked → no-op 204.

Register behavior (P1-001, FR-A-01): the email is trimmed +
lowercased before storage (the column is citext, so the match
is case-insensitive either way); the password is Argon2id-hashed
(params from `PF_ARGON2_*`, defaults m=64 MiB/t=3/p=4 — P1-027) and
never stored, logged, or echoed — the 201 body is the user
without any hash field. Password rule (P1-001, extended P1-026):
minimum 12 characters (NIST SP 800-63B), never trimmed; the
whole password must not be one of the 10,000 most commonly used
passwords (422 `common_password` — the blocklist is zxcvbn's
embedded ranked passwords dictionary, top 10k by rank; no
external list is downloaded); zxcvbn score >= 3 (422
`too_weak` — the crate's own "too weak" line). The same three
rules gate the reset flow's new password (P1-025's
`POST /v1/auth/reset-password` — a weak new password is 422
before the token is consumed). Optional HIBP k-anonymity check
(P1-026, `PF_PASSWORD_PWNED_CHECK`, default off): when on, the
register + reset services send only the first 5 hex chars of the
password's SHA-1 to `PF_PASSWORD_PWNED_URL` (default
`https://api.pwnedpasswords.com`) and reject a password whose
suffix is in the returned range (422 `pwned_password`); any
transport error or non-2xx answer fails open (warn logged, the
registration/reset continues). Opt-in because it contacts a
third party per registration/reset — the full hash and the
password never leave the machine, but the 5-char prefix narrows
the password to ~2^20 candidates and reveals that a check
happened. `accept_tos_version` must equal
the current version (`PF_TOS_CURRENT_VERSION`, default "v1") and
is recorded on the user row; `accept_aup_version` must equal
the current version (`PF_AUP_CURRENT_VERSION`, default "v1")
and is recorded the same way — both are required, a missing
one is a 422 field error (`required`). A disposable-email domain (config
`PF_DISPOSABLE_EMAIL_DOMAINS`) is a 422 field error
(`disposable_email`); a wrong ToS version is a 422 field error
(`tos_version_mismatch`), a wrong AUP version a 422 field error
(`aup_version_mismatch`). Rate limit (P1-020): the
`register_email` bucket (5 burst / 1 per min,
`PF_RATE_LIMIT_REGISTER_EMAIL_*`, keyed by the sha256 of the
normalized email), checked FIRST — before the policy checks,
the hash, and the audit, so a denied request does no work at
all; a denial is 429 `PF-3007` with `Retry-After` and the
bucket's trio, and duplicate attempts spend the bucket too. A duplicate email is 409 `PF-2011`
Conflict with the generic `conflict` body — the body never names
the email (no enumeration detail), though the status itself
distinguishes duplicate (409) from new (201). The verification
mail is *queued* in the outbox (template `verify-email`, payload
`{user_id, token}` — the token is minted by P1-002's
`issue_verification`, recipient as sha256 only) in the same
transaction as the user row. Audit: `register.attempt` (anonymous,
email as sha256) + `register.success`, in the same transaction as
the user row and the outbox enqueue.

Profile behavior (P1-005, FR-A-01): `GET /v1/me` returns the
profile (id, email, display name, verification state, role,
status, created at) + the current plan (the live subscription's
plan, else Free) + today's quota snapshot (the two daily
buckets: limit / used / remaining). `PATCH /v1/me` sets the
display name and/or records an email-change intent. Both routes
take the auth extractor's Bearer leg (below) — no credential,
a malformed JWT, or a JWT for an unknown user is 401 `PF-1001`;
an expired JWT is 401 `PF-1011`. Display name rule: trim, 1–100
characters, no control characters (422 `required` / `too_long` /
`invalid_display_name`). An `email` value stores `pending_email`
only — it is validated (shape + disposable denylist, the same
rule as registration), must differ from the current email (422
`email_unchanged`), and is duplicate-checked against other
accounts (409 `PF-2011`, the same enumeration trade-off as
registration: the check is a courtesy, the swap in P1-006
enforces uniqueness via the citext unique constraint on
`email`). No mail is sent and no swap happens in P1-005 —
P1-006 mints the verification token, notifies the old address,
and swaps on verify. `email: null` clears a pending intent;
`display_name: null` clears the name; absent fields leave the
value unchanged; a PATCH with no fields is a no-op 200 (no
write, no audit). The update + the `profile.update` audit are
one transaction; the audit's `after` carries only what changed
— the display name plainly, the pending email as sha256 (the
P1-001 rule: no raw email in audits). GET is not audited (reads
aren't audited in this codebase). The quota snapshot is computed
by the shared entitlements service from the plan's entitlements
jsonb + today's `usage_counters` row (no row = zero usage) —
the quota middleware (P1-051) MUST reuse that service, so the
snapshot and the middleware agree by construction; the AC
"snapshot matches quota middleware" is verified by P1-051 when
the middleware lands (there is no middleware to compare against
yet — the same honest-scope pattern as P0-104). Serde trap,
found by the failing test: a double `Option<Option<String>>`
PATCH field does NOT distinguish JSON `null` from a missing
field with plain derive (`null` deserializes as the outer
`None`) — the fields carry an explicit `deserialize_with`
that maps `null` to `Some(None)` (clear) and leaves missing
as `None` (unchanged).

Auth extractor, Bearer token (P1-005, FR-A-02): the extractor
verifies a `Bearer <jwt>` (HS256 signature + expiry +
not-before, leeway 0) against `PF_JWT_SECRET`, loads the
`sub` as a user, and yields a verified context carrying that
user + the role from the user row. The role is re-read from
the database on EVERY request (P1-022): a role change takes
effect immediately on the same token — a demoted admin loses
admin access at once (403 `PF-1002`) while their user routes
still work, a promoted user gains admin access at once, and
a token whose embedded `role` claim says "admin" for a plain
user is still treated as that user (the claim is never
trusted — proven by test). A tampered token (flipped payload
character, or the same claims signed with another secret) is
401 `PF-1010`; a token whose `nbf` is in the future is
immature — 401 `PF-1010`, never `PF-1011` (expired). The
locked claims shape is now nine keys (P1-022 adds `nbf` =
`iat` on every minted token; a pre-P1-022 token without
`nbf` still verifies — it defaults to 0, long past). A Bearer
API key verifies by sha256 hash lookup (P1-034, FR-A-06):
the lookup is live-keys only (a revoked key reads exactly
like an unknown one — 401 `PF-1001`), the owner must be
`active` (ADR-0024 — suspend revokes sessions but not keys,
and a key has no expiry), and then the scope check runs by
route — jobs writes need `jobs:write`, jobs reads
`jobs:read`, webhook endpoints `webhooks:manage` — a key
without the route's scope, or on a route the table does not
name, is 403 `PF-1002` (fail closed; keys never reach admin
routes). A verified use re-stamps `last_used_at`, throttled
to once per 300 s; a denied request is not a use. The key's
`rate_limit_tier` rides the verified context — resolved
here, enforced by P1-037 (FR-A-06): after the scope check
the extractor spends one token from the key's tier bucket
(`default` 60 burst / 60 per min — lower than the user IP
tier 120/120 by design — or `high` 600/600, set out of
band on the row; NULL or an unknown name means default);
an empty bucket answers 429 `PF-3007` with `Retry-After`
and the key bucket's `X-RateLimit-*` trio, and repeated
trips write one `api_key.rate_limit_tripped` audit row per
key per hour. A session cookie, alone, is 401 `PF-1001` — FINAL (P1-016):
the `detag_refresh` cookie holds a refresh token, which is
not an access credential. User status is NOT checked here —
suspension revokes sessions at suspend time (P1-008); a token
issued before suspension staying valid until expiry (≤ 15
min) is that ticket's design space, not this extractor's.

Cookie + bearer dual auth (P1-016, FR-A-02): the web client
holds TWO things — the access token in memory (sent as
`Authorization: Bearer <jwt>` on API calls, exactly like an
API client) and the refresh token in the httpOnly cookie
(`detag_refresh`: `HttpOnly; Secure; SameSite=Lax;
Path=/v1/auth; Max-Age=2592000`). The cookie exists only for
`POST /v1/auth/refresh` (P1-014). Precedence is Bearer wins:
a request carrying both is authenticated by the Bearer token
and the cookie is ignored, never validated as an access
credential (a forged cookie alongside a valid Bearer token
does not fail the request; a valid refresh token alongside a
Bearer token adds nothing). The cookie's `Path=/v1/auth`
means a browser sends it only to `/v1/auth/*` — never to a
protected route (`/v1/me`, `/v1/admin/*`) — so the extractor
never sees it there from a real browser at all. CSRF
posture: `SameSite=Lax` means a cross-site `fetch`/XHR POST
does not carry the cookie, so `POST /v1/auth/refresh` from
another origin has no token to rotate; a top-level GET
navigation DOES carry it — but there is no state-changing
GET (every mutation is POST/PATCH/DELETE, every GET is a
read, and `GET /v1/auth/refresh` is 405), so a navigated GET
cannot rotate a session or change anything. `HttpOnly` keeps
the refresh token out of JavaScript (defense-in-depth, not a
cure for XSS — same-origin XSS can still call `/refresh`
itself); `Secure` keeps it off plain HTTP in production
(`http://localhost` is a secure context, so dev still works).
The access token is never a cookie: a stolen one is worth at
most 15 minutes, and the refresh token that mints the next
one never appears in a request body or a log line.

Email change (P1-006, FR-A-01): setting a NEW `pending_email`
via `PATCH /v1/me` triggers, in the same transaction as the
profile update + audit, a change token (single-use, 24h,
hash-only, purpose `email_change` — the token table's
`purpose` column, migration 20261113050515) and TWO mails:
the verification mail to the NEW address (template
`email-change-verify`, payload `{user_id, token}`) and the
takeover alert to the OLD address (template
`email-change-alert`, payload `{user_id}` — no token, and the
new address never appears in it). `POST
/v1/auth/confirm-email-change` consumes the token and swaps
the email to the pending address (clearing the intent,
setting `email_verified_at` — the token was delivered to the
new address, so the new address is verified by it) in one
transaction (consume + swap + `email.change` audit, the audit
carrying both addresses as sha256 only). Unknown / used /
wrong-purpose token → 401 `PF-1010` (a registration token
presented here is invalid — the purposes are never
interchangeable); expired → 401 `PF-1011`; an address taken
by another account while it was pending → 409 `PF-2011` (the
swap is the enforcement point for the P1-005 intent-time
duplicate check, which was only a courtesy — the failed swap
rolls the whole transaction back, so the token stays unused
and the intent stays pending). A token whose intent was
cleared meanwhile → 401 `PF-1010` (the swap's
`pending_email IS NOT NULL` guard finds no row). Clearing a
pending intent deletes the live change token (purpose-scoped
— a registration token survives, so clearing must not force
the user to re-verify their current address). Re-PATCHing the
SAME pending address is a no-op (no new token, no new mails)
— re-trigger by clearing + re-setting. One-live-token
consequences: a resend-verification mints a `verification`
token and kills a live change token (the pending intent
survives on the user row); an email-change PATCH kills a
live registration token (after the swap the user is
verified, so the registration token is moot — if the change
is abandoned instead, the user must resend verification).
The outbox accumulates one mail per mint — a superseded
mail stays queued with a dead token (its link 401s), the
same as the resend flow; only the token row is the live
credential.

Account deletion (P1-007, FR-A-01): `DELETE /v1/me` requests
deletion — it does NOT delete the account. The account enters
the 30-day grace (`status = 'deletion_pending'`, `deleted_at`
= now; `GET /v1/me` shows both, so the client can display the
grace), and the nightly purge hard-deletes it 30 days later
unless a login cancels it. The request + the
`account.delete_requested` audit + the confirmation mail
(template `account-deletion`, payload `{user_id}`, to the
address on record) are one transaction. A second DELETE while
already pending is a no-op 204 — the grace runs from the FIRST
request (no refreshed `deleted_at`, no second audit row, no
second mail). A login during the grace cancels the deletion
(`status` back to `active`, `deleted_at` cleared,
`account.delete_cancelled` audited) in the same transaction as
the new session — a second concurrent login that finds the
account already active is not an error. The purge itself is
the gc binary (`detag-gc --purge-users`, dry-run by default):
one transaction per user (the `account.purged` audit row +
the hard delete), the run continuing past per-user failures.
The cascade is the data-model doc's: sessions, jobs (+
artifacts, job events, quality reports via jobs), uploads,
subscriptions, usage counters, idempotency keys and
verification tokens are `ON DELETE CASCADE`; audit rows
survive with `actor_user_id` intact (no FK on the actor —
migration 20261113062352 dropped it: the actor is a
historical fact, and the FK's `ON DELETE SET NULL` was an
UPDATE the append-only trigger forbids, so the purge could
never delete a user with audit rows); outbox rows survive
(they are addressed by hash — a queued mail to a purged
account is undeliverable, and its link 401s because the
token row is gone with the user). The purge does NOT delete
S3 objects itself: the row delete makes them orphans and the
next gc sweep deletes them (rows first, objects after, via
the sweep, is the safe order). The cascade needed two more
corrections in the same migration: the `job_events` /
`attestations` append-only triggers are UPDATE-only now
(history can never be rewritten; DELETE is the purge's
erasure path — keeping those rows would retain the user's
data after erasure, and no app code deletes them directly),
while the `audit_logs` trigger keeps its DELETE branch (the
audit trail is never deleted). The purge test proved the
conflict first (purge_one failed with "table audit_logs is
append-only") — the migration is the fix, with its own live
test (`migration_purge_cascade_triggers.rs`).
| POST | `/v1/auth/login` | none | email, password → access_token, expires_in (+ sets refresh cookie) |
| POST | `/v1/auth/refresh` | cookie | → new access token, rotated refresh (reuse ⇒ revoke all sessions PF-1007) |
| POST | `/v1/auth/logout` | cookie | → 204, revoke presented session; clears the refresh cookie |
| POST | `/v1/auth/logout-all` | bearer | → 204, revoke every session; clears the refresh cookie |
| POST | `/v1/auth/forgot-password` | none | email → always 204 (no enumeration) |
| POST | `/v1/auth/reset-password` | none | token, new_password → 204, revoke all sessions |
| GET | `/v1/me` | user | profile + plan + quota snapshot + consent section (P1-095: accepted tos/aup versions, current versions, `up_to_date` — the re-accept banner) |
| PATCH | `/v1/me` | user | email change / profile fields (email change re-verifies) |
| DELETE | `/v1/me` | user | request deletion → 204 (30 d grace, purge deletes) |
| POST | `/v1/me/consent` | user | re-accept the current ToS + AUP versions → 200 updated profile (P1-095: body `{accept_tos_version, accept_aup_version}`, each must equal its current version — else 422 `tos_version_mismatch` / `aup_version_mismatch`; audited `user.consent_accepted`; an already-current re-accept is a no-op 200 with no write and no audit; a bump of `PF_TOS_CURRENT_VERSION` / `PF_AUP_CURRENT_VERSION` flips `up_to_date` false until this call clears it — the bump gates no other endpoint) |
| GET | `/v1/me/onboarding` | user | onboarding checklist (P1-096: five steps — verify email, accept ToS, first upload, first job, optional API key — each with `completed` + `completed_at`; `all_done` means the four required steps are complete; a read model over the user row + first upload/job/key rows + the latest `user.consent_accepted` audit row; a read writes nothing; API keys 403) |
| GET | `/v1/me/email-preferences` | user | email prefs (P1-103: `weekly_digest` + `marketing`, each defaulting to `true`; a read writes nothing; API keys 403) |
| PUT | `/v1/me/email-preferences` | user | set email prefs (P1-103: body `{weekly_digest?: bool, marketing?: bool}`, at least one required — empty body 422, unknown field 422, non-bool 422; a no-op PUT is a 200 with no write and no audit; a real change is one transaction — settings update + one `user.email_prefs_updated` audit row; API keys 403) |
| GET | `/v1/me/sessions` | user | list sessions (device, created, last_seen) |
| DELETE | `/v1/me/sessions/{id}` | user | revoke one |
| POST | `/v1/me/export` | user | request data export (async, emailed link) |

### API keys
| Method | Path | Notes |
| --- | --- | --- |
| GET | `/v1/api-keys` | list (prefix + last4 only) |
| POST | `/v1/api-keys` | create; full secret shown once; scope: `jobs:write`, `jobs:read`, `webhooks:manage`. Secret is `pf_live_` + 24 random bytes base64url (32 chars); only its sha256 is stored (`secret_hash`, unique). Response 201 carries the full secret once (id, name, prefix, secret, scopes, created_at); listings show prefix + last4 only. Name: display-name rules (1–100 chars, no control chars); scopes: ≥1, each known, no duplicates — else 422 `PF-2002`. Max 10 live keys per user (revoked do not count) — the 11th is 409 `PF-2011`; the count + insert run under the user's row lock so concurrent creates cannot overshoot. Creation is audited (`api_key.created`, no secret/hash). No plan gate and no verified-email requirement in P1-033 (see ASSUMPTION-015 in ISSUES.md). Verification is P1-034: hash lookup (live keys only), owner must be `active` (ADR-0024), scope check by route (jobs writes `jobs:write`, jobs reads `jobs:read`, webhook endpoints `webhooks:manage` — anything else 403 `PF-1002`); a verified use re-stamps `last_used_at`, throttled to once per 300 s. |
| POST | `/v1/api-keys/{id}/rotate` | rotate (P1-035): mints a replacement secret (same name + scopes, new row) and keeps the old secret valid for the overlap window (`PF_API_KEY_ROTATION_OVERLAP_SECS`, default 86400 s / 24 h) — the old row's `expires_at` is set to `now + overlap`, then it reads as dead (401 `PF-1001`) and stops counting toward the cap. Response 201 carries the NEW secret once (same shape as create). Rotation is exempt from the 10-live-keys cap (it replaces, it does not add); a key cannot rotate (403 `PF-1002` — the route is not in the extractor's scope table). Unknown id, another user's id, or a revoked key are all 404 `PF-2010` (no enumeration). Rotation is audited (`api_key.rotated`, old + new ids/prefixes, no secret/hash). |
| DELETE | `/v1/api-keys/{id}` | revoke (P1-036): stamps the row's `revoked_at` and denylists the key's sha256 in Redis (`pf:revocation:api-key:{hash}`, 24 h TTL) — the secret dies immediately (its next use is 401 `PF-1001`, no grace, no overlap) and stops counting toward the 10-live-keys cap. Response 204, no body. A key cannot revoke (403 `PF-1002` — the route is not in the extractor's scope table). Unknown id or another user's id are 404 `PF-2010` (no enumeration); re-revoking your own dead key is a no-op 204 with no second audit (DELETE is idempotent). Revocation is audited (`api_key.revoked`, id + name + prefix, no secret/hash). The DB is the authority (the lookup excludes revoked rows); the denylist only accelerates the kill for cached entries, and both reads fail open on a Redis error. |

### Uploads
| Method | Path | Notes |
| --- | --- | --- |
| POST | `/v1/uploads` | body: filename, bytes, kind(image/video) → upload id, part size, presigned part URLs (multipart), attestation required in body |
| POST | `/v1/uploads/{id}/complete` | parts + sha256 verify → `ready`; server re-sniffs magic bytes + extracts metadata |
| POST | `/v1/uploads/{id}/abort` | cancel multipart, cleanup |
| GET | `/v1/uploads/{id}` | status, metadata summary, detected kind |

### Jobs
| Method | Path | Notes |
| --- | --- | --- |
| POST | `/v1/jobs` | body: upload_id, mode(auto/manual/detect_only/metadata_only), hints[], format_policy, strip_metadata, provenance(preserve/strip-gated), webhook_url? → 202 job; quota pre-check, then the attestation gate (P1-094: no attestation row for the upload → 403 `PF-4001`) |
| GET | `/v1/jobs` | cursor page; filters: status, kind, created_after |
| GET | `/v1/jobs/{id}` | full job incl. stage, progress, quality report when done |
| POST | `/v1/jobs/{id}/cancel` | queued/running |
| POST | `/v1/jobs/{id}/retry` | failed/quality_failed (counts against quota) |
| GET | `/v1/jobs/{id}/events` | SSE: `progress`, `stage`, `done`, `failed`; heartbeat 15 s |
| GET | `/v1/jobs/{id}/result` | signed output URL + report + artifacts list (detect_only: mask URL + detections) |
| GET | `/v1/jobs/{id}/report` | quality report JSON standalone |

#### `detect_only` (P2-095, FR-D-04 / FR-J-01 / FR-J-09)

A `detect_only` job runs the engine's intake → detect → plan only — no inpaint stage, no output image — through the worker (`apps/worker/src/pipeline.rs`): the worker reads the upload bytes from storage, runs `Engine::detect_only` in a blocking thread, and writes three artifacts (one of each type per job; a retry refreshes them, never duplicates them):

| Artifact | Type | Content |
| --- | --- | --- |
| `mask.png` | `mask` | the removal mask (PNG, 255 = would remove) |
| `detections.json` | `detections` | the engine `DetectionResult` (schema version, engine version, regions, timings) |
| `report.json` | `report` | the minimal report: `{job_id, mode, engine_version, input{format, width, height}, detections, mask_sha256, timings{total_ms}}` |

The report is a job-level document, not the engine's full `Report` and not a `quality_reports` row (a gate pass|fail is meaningless with no QC stage). Hints merge the same way as the dry-run (P2-092, ADR-0153): hints present → `Union`, absent → `Auto`. Artifact expiry is the owner's plan `result_ttl_hours` (Free 6 h / Pro 24 h / Business 72 h). A `detect_only` job counts as one image-job unit against the daily quota (`kind='image'` in `usage_by_key` — no code change, documented here). A deterministic failure (bad payload, wrong kind/mode, held job, upload not `ready`, missing bytes, engine error) fails the job with an error document and acks; a transient storage/DB failure retries under the P0-077 policy.

#### Hints (`POST /v1/jobs` body, `hints[]` — P2-090, FR-D-03 / FR-J-01)

```json
{ "type": "box", "coords": [10, 20, 120, 40], "label": "logo" }
{ "type": "polygon", "coords": [[10, 20], [130, 20], [130, 60], [10, 60]] }
```

- `box`: `coords` is exactly `[x, y, width, height]` in pixels; `width` / `height` are `>= 1`; `x + width <= image_width`, `y + height <= image_height`.
- `polygon`: `coords` is `[[x, y], ...]`, at least 3 points; every point inside the image (`x < width`, `y < height`); no duplicated closing point.
- `label`: optional, at most 128 chars; a UI annotation only, never affects the mask.
- At most 50 hints per request; an empty list is valid (manual mode with no hints is an empty mask).
- Hints are validated against the ORIGINAL (stored-file) dims and converted to the decoded-space mask with the EXIF orientation transform before rasterizing (P2-091, `hints_to_mask`); the mask is dilated by the policy radius (2 px, ADR-0081); an empty list is an empty mask. Mode mapping (P2-092, `MergeMode`, ADR-0153): Jobs `mode` `auto` = detections only; `manual` = hints + detections merged, hints precedence (`Union` — FR-D-03); `detect_only` follows the same merge as the job mode (dry-run parity); `metadata_only` never touches regions (hints with `metadata_only` are rejected at the API layer). The engine also has a hints-only `Manual` mode with no API mode yet. Hints + `auto` is rejected (fail-closed, never silently dropped). Schema + validation + conversion + merge: `crates/engine/src/hints.rs` (`Hint`, `validate_hints`, `hints_to_mask`) + `crates/engine/src/merge.rs` (`MergeMode`, `merge_regions_for_mode`, `merge_masks`).
- **Error shape (P2-093, the UX contract):** any hint violation is **400 `PF-2008`** (`invalid_hints`) with `field_errors` — the one 400 that carries them, so the web console can highlight the exact field instead of a bare "invalid hints". One entry per failed field, in request order; the first failure wins (`validate_hints` stops at it, so a body never reports two). Messages are generic (they never echo the offending value).
  ```json
  { "type": "https://docs.pureframe.dev/errors/PF-2008", "title": "invalid_hints",
    "status": 400, "code": "PF-2008", "detail": "the mask hints are invalid",
    "field_errors": [{ "field": "hints[0].coords", "code": "box_out_of_bounds",
      "message": "box must lie inside the image" }] }
  ```
  | Field | Code | When |
  | --- | --- | --- |
  | `hints` | `too_many_hints` | more than 50 hints in one request |
  | `hints` | `hints_not_allowed_for_mode` | hints sent with `mode` `auto` or `metadata_only` (hints are not used in either mode) |
  | `hints[i].coords` | `box_empty` | a box with zero width or height |
  | `hints[i].coords` | `box_out_of_bounds` | a box past the stored image edge |
  | `hints[i].coords` | `polygon_too_few_points` | a polygon with fewer than 3 points |
  | `hints[i].coords[j]` | `point_out_of_bounds` | polygon point `j` outside the image |
  | `hints[i].label` | `label_too_long` | a label over 128 chars |
- **Check order:** mode rejections first (they need no DB — a request invalid on its face is rejected before quota or attestation are consulted), then the dims validation against the upload's stored dims (before the quota pre-check, so an invalid request never spends quota), then quota, then attestation. A body with no `upload_id` names no upload to validate against and reaches the stub; an upload with no probed dims yet skips the bounds check (the engine still validates at prepare time). Unknown `type` is rejected (422 `PF-2002`, the malformed-body path — serde cannot parse the untagged shape); unknown fields are ignored.
- **Max sizes:** at most 50 hints; label at most 128 chars; coords are `u32` pixels inside the stored image (each side at most 8000 px, total at most 64 MP — P0-104); the jobs body cap is 1 MiB (over-cap is 413 `PF-2003`). No per-hint byte cap beyond the body cap — 50 hints fit in a few KiB, so the cap is never the binding limit.
- **Operator guide:** `docs/manual-mode-guide.md` (P2-096) — when to use manual mode, expected quality behavior, and the screenshot flow the Phase 4 console must implement.

### Billing
| Method | Path | Notes |
| --- | --- | --- |
| GET | `/v1/plans` | public plan matrix + quotas |
| GET | `/v1/billing/subscription` | current state |
| POST | `/v1/billing/checkout` | JWT only (an API key is 403 — no billing for keys); body `{"plan_code": "pro"}` → `{"id": "cs_...", "url": "https://checkout.stripe.com/..."}`; price from the plan config, customer reused from the user's subscription rows; `Idempotency-Key` honored (replay returns the stored session, reuse with a different request is 409 `PF-2011`); success `{PF_PUBLIC_BASE_URL}/billing/success?session_id={CHECKOUT_SESSION_ID}`, cancel `{PF_PUBLIC_BASE_URL}/billing/cancel`. P1-069 (FR-P-03): a live subscription changes what the call IS — the same plan is 422 `not_purchasable` ("already subscribed to this plan"); an upgrade returns 200 with the session plus a proration preview (`credit`/`charge`/`net` in paise for the unused remainder, `effective_at` = now; the live provider subscription id rides to the adapter as session `subscription_data` metadata `detag_upgrade_from`); a downgrade (including to Free) returns 202 with the scheduled change (`effective_at` = the current period end, proration all zero) and no provider call — the change is stored in `scheduled_plan_changes` and applied by the webhook handler when the period rolls (paid target moves the row's plan, Free target cancels the row, `billing.subscription.plan_changed` audit); a second pending change is 409 `PF-2011`; a downgrade replay returns the stored 202 |
| POST | `/v1/billing/portal` | P1-067 (FR-P-03): JWT only (an API key is 403 — no billing for keys); no body → `{"url": "https://billing.stripe.com/..."}`; customer reused from the user's subscription rows (newest `provider_customer_id`, live or canceled); no customer on file is 404 `PF-2010`; billing unconfigured is 503 `PF-5005`; provider failure is 500 `PF-5000`; return URL `{PF_PUBLIC_BASE_URL}/billing`; no idempotency (every call mints a fresh short-lived session), no audit row (nothing durable is created — subscription changes made inside the portal land with the webhook) |
| GET | `/v1/billing/invoices` | P1-068 (FR-P-03): JWT only (an API key is 403 — no billing for keys); newest first, mapped to our shape (`id`, `number`, `amount`, `currency`, `status`, `created_at`, `hosted_url`, `download_url` — the Stripe-hosted PDF); cached 5 minutes per customer in Redis (`pf:cache:invoices:{customer_id}`, SETEX 300, fail-open); a user with no provider customer gets 200 with an empty list and no provider call; billing unconfigured is 503 `PF-5005`; provider failure is 500 `PF-5000`; no audit row (a read creates nothing) |
| GET | `/v1/usage` | P1-080 (FR-P-07): the caller's own usage — `today` + the 30 daily buckets ending today (oldest first, missing days are zeros, `today` duplicates the last bucket) from the durable `usage_counters` rows (the DB is the source of truth, never the Redis hot hash); JWT callers get the buckets and no `by_key` field at all, API-key callers with `jobs:read` additionally get today's per-key breakdown (`by_key`: calling key, sibling keys, and the unattributed row for web / JWT-created jobs, ordered by images desc) — the billing exception to "no billing for keys" (ADR-0044); a key without `jobs:read` is 403 `PF-1002`, anonymous is 401 `PF-1001`. A user who used nothing gets zeros, not a 404; no audit row (a read creates nothing). The per-key `video_seconds` is 0 until Phase 2 records durations (jobs carry no duration — the count is in `video_jobs`); the buckets' `video_seconds` are real. |
| POST | `/v1/webhooks/stripe` | provider-signed; idempotent (event table) — P1-063 (FR-P-04): the raw body is read as bytes (the signature covers the exact bytes), verified with `Stripe-Signature` via the provider (`construct_event`: real HMAC-SHA256 + 5-min timestamp tolerance); a missing/wrong/tampered signature is 400 `PF-2013` (the endpoint's only 4xx), billing unconfigured is 503 `PF-5005`, and every verified delivery is 200 with `{"received": true}` — unless the handler itself fails (the database, or a provider call — P1-065): then it is 500 `PF-5000` so Stripe retries, and the redelivery re-dispatches the still-undispatched event. The event is stored in `webhook_events` (UNIQUE `(provider, event_id)`) before dispatch — a redelivery inserts nothing and is answered 200 without dispatching twice (replay no-op), and `dispatched_at` is stamped once the event is mapped + handed to the dispatcher. A verified-but-unparseable envelope, an ignored type, or an unmappable event is logged + 200 (no retry storm). No auth extractor runs (the signature IS the credential; the matrix row is `Ignored`). P1-065 (FR-P-04) applies the mapped event: `checkout.session.completed` creates the subscription row (user from the session's `client_reference_id`, status/period-end/prices from a fresh `fetch_subscription`, plan from the price's `plans.stripe_price_id` match, `billing.subscription.created` audit in the same transaction, no lifecycle mail — except a row created already-`past_due`, which mails the day-0 `subscription-dunning` mail in the same transaction, P1-070); `customer.subscription.created`/`updated` move the row through P1-064's state machine (guarded write + `billing.subscription.status_changed` audit + lifecycle mail); `customer.subscription.deleted` cancels it; `invoice.paid` moves nothing; `invoice.payment_failed` moves the linked subscription to `past_due` (dunning). Anything about the event (no user, unknown subscription/price, missing row, one-off invoice, machine-rejected move) is logged + 200. |
| POST | `/v1/webhooks/razorpay` | flagged; HMAC verify; flag off → 404 `PF-2010` (P1-073). P1-074 (FR-P-04): the live receiver, the Stripe mirror — the raw body is read as bytes, verified with `X-Razorpay-Signature` via the provider (`hex(hmac_sha256(webhook_secret, raw_body))`, constant-time, no timestamp/tolerance); a missing/wrong/tampered signature is 400 `PF-2013` (the endpoint's only 4xx), Razorpay unconfigured — or Stripe active instead — is 503 `PF-5005`, and every verified delivery is 200 with `{"received": true}` — unless the handler itself fails (the database, or a provider call): then it is 500 `PF-5000` so Razorpay retries, and the redelivery re-dispatches the still-undispatched event. Razorpay sends no event id, so the ledger key is the SHA-256 hex of the raw body (UNIQUE `(provider, event_id)` is the idempotency — a redelivery inserts nothing and is answered 200 without dispatching twice). The mapped event is applied through P1-065's handler: `subscription.authenticated` creates the subscription row (user from `notes.detag_user_id`, status/period-end/prices from a fresh `fetch_subscription`, plan from the `razorpay_plan_id` match — the handler tries `by_stripe_price_id` then `by_razorpay_plan_id`); status events move the row through P1-064's state machine; terminal events cancel it. No auth extractor runs (the signature IS the credential; the matrix row is `Ignored`). |

### User webhooks (entitled plans)
| Method | Path | Notes |
| --- | --- | --- |
| GET/POST | `/v1/webhook-endpoints` | HTTPS-only URL, secret returned once, events subset |
| DELETE | `/v1/webhook-endpoints/{id}` | — |
| GET | `/v1/webhook-endpoints/{id}/deliveries` | status, response code, attempts |

Delivery: `PF-Signature: sha256=<hmac(secret, body+timestamp)>`, `PF-Timestamp` header, replay window 5 min, retries 1/5/60 min, then dead.

### Admin (role: admin; support role gets read-only subset)

The capability table is the single source:
`apps/api/src/authz.rs` (`Capability`, one code constant
per admin operation — reads admit admin + support, writes
and impersonation admit admin only) — the guards consult
it and `apps/api/tests/authz_matrix.rs` walks it live
(P1-042, FR-A-07). Since P1-043 the guard is on every
admin route, live or stub: the stubs take `admin_stub` /
`admin_read_stub` (guard first, 501 after), so an
unauthenticated or wrong-role caller never sees a 501. Since
P1-044 the support contract is pinned on its own: support
reads the two live views with real rows (users search, jobs
list — no key material), is admitted on all 8 stub reads
(501), and every one of the 9 writes is 403 `PF-1002` with
no state change. Since P1-046 the audit is automatic:
`apps/api/src/audit_middleware.rs` sits on the `/v1/admin`
nest and writes exactly one audit row for a successful admin
write from the route metadata in `Capability`
(`audit_action_for` / `audit_target_type_for` — one action
per write route, reads never audited); the three live writes
(suspend / restore / impersonate) keep the row their
services write inside the mutation's transaction and mark
the response `AuditHandled`, so the middleware stands down
and the row exists exactly once. The full rendered matrix
is the admin guide (`docs/06-DELIVERY/07-admin-guide.md`,
P1-047).
| Method | Path | Notes |
| --- | --- | --- |
| GET | `/v1/admin/metrics/dashboard` | jobs today, success rate, p95, queue depth, MRR, DAU |
| GET | `/v1/admin/users?query=` | search (email/name/id prefix), cursor pagination, plan + status + usage today; admin + support |
| GET | `/v1/admin/users/{id}` | P1-106 (FR-C-02): the support user view — profile, plan, usage summary (today + all-time totals), the 10 newest jobs, the live sessions (P1-019 shape), and the ticket notes (P1-110 — the append-only list, oldest first) for one user; admin + support (read-only role); a verified plain user is 403 `PF-1002`, an API key is 403, anonymous is 401 `PF-1001`. A user who does not exist is 404 `PF-2010`; a user with no subscription is Free, no jobs or no live sessions is `[]`, unused usage is zeros. No secrets anywhere in the shape (ADR-0065) and no audit row (a read creates nothing). |
| POST | `/v1/admin/users/{id}/suspend` | body: reason; audited |
| POST | `/v1/admin/users/{id}/restore` | audited |
| POST | `/v1/admin/users/{id}/warn` | P1-091 (FR-C-02): the ladder's first rung — body: reason; audited as `user.warned`; the `enforcement-warning` mail goes out |
| POST | `/v1/admin/users/{id}/terminate` | P1-091 (FR-C-02): the ladder's third rung — body: reason; requires `suspended`, audited as `user.terminated`; the `enforcement-termination` mail goes out |
| POST | `/v1/admin/users/{id}/notes` | ticket notes (P1-110, FR-C-02): body `{body}` 1–2000 chars after trimming, no control characters, unknown keys 422; admin only (support 403 `PF-1002`, anon 401 `PF-1001`, API key 403); unknown user 404 `PF-2010`; any status may be noted. Appends one note `{id, author_id, author_role, body, created_at}` to `users.support_notes` (jsonb list) — append-only twice over: one repo fn appends, and the `users_support_notes_append_only` trigger raises on any UPDATE that drops or rewrites an element (a live test proves a truncation fails). 200 with `{user_id, notes}` — the full list after the append, oldest first. One `admin.users.note_added` audit row in the same transaction (after `{note_id, body_chars}` — NO verbatim body in the audit row). Support reads the notes through the P1-106 view, not through this endpoint. |
| POST | `/v1/admin/users/{id}/quota-grant` | P1-107 (FR-C-02): the manual quota grant — body: `{images?, video_seconds?, ttl_hours, reason}`; an admin-only, audited, expiring bump to the user's daily limits (the snapshot adds the SUM of unexpired grants to the plan's limits; grants stack; a grant applies on every day while unexpired). `ttl_hours` 1–168 (one week — longer is a plan change, use the plan editor); each amount ≥ 1 if present, at least one required; reason 1–500 chars; all validation failures collected. 200 with the grant (not 201 — an admin action on a user); unknown user 404 `PF-2010`; any status may be granted (suspension still blocks job creation upstream). Audited exactly once as `admin.users.quota_granted` in the same transaction as the insert (after `{images, video_seconds, expires_at, grant_id}`, reason verbatim). Expiry is honoured by the quota middleware (the AC): past expiry the grant contributes nothing. |
| POST | `/v1/admin/billing/subscriptions/{id}/cancel` | support cancel (P1-071, FR-P-03): body: reason; admin only; cancels NOW, audited as `billing.subscription.status_changed` |
| POST | `/v1/admin/billing/subscriptions/{id}/refund` | refund tool stub (P1-108, FR-C-02): body: reason; admin only; guided checklist + dashboard deep-link, audited as `billing.refund.requested` |
| GET | `/v1/admin/users/lookup` | user lookup helper (P1-109, FR-C-02): query: exactly one of `email` / `id` / `job_id`; admin + support; resolves to the P1-106 view, audited as `admin.users.lookup` (misses audit too) |
| GET | `/v1/admin/usage/{id}` | P1-081 (FR-P-07): the admin usage view — the P1-080 shape for an arbitrary user: `today` + the 30 daily buckets ending today (oldest first, missing days are zeros) from the durable `usage_counters` rows, plus the all-time `totals` (the SUM over every row the user has, not just the window) and today's per-key breakdown `by_key` (always present here — an admin sees everything; calling key, sibling keys, and the unattributed row, ordered by images desc). Admin + support (read-only role); a verified plain user is 403 `PF-1002`, an API key is 403, anonymous is 401 `PF-1001`. A user who does not exist is 404 `PF-2010`; a user who exists but used nothing gets zeros, not a 404. No audit row (a read creates nothing); the DB is the source of truth, never the Redis hot hash. The per-key `video_seconds` is 0 until Phase 2 records durations (jobs carry no duration — the count is in `video_jobs`); the buckets' and totals' `video_seconds` are real. |
| GET | `/v1/admin/usage/{id}/export` | P1-081 (FR-P-07): the same 30-day window as CSV, for billing disputes — one header row (`date,images,video_seconds`) plus one row per day, oldest first, trailing newline; no totals row (a dispute tool sums the rows itself, and a totals row would break a parser that expects every row to be a date). `text/csv; charset=utf-8` with `Content-Disposition: attachment; filename="usage-{id}.csv"`. Same auth as the JSON view (admin + support; plain user or key 403, anonymous 401, unknown user 404, unused user gets the header plus 30 zero rows). |

Suspend/restore (P1-008, FR-A-01): `POST
/v1/admin/users/{id}/suspend` takes `{"reason": "..."}` (1–500
characters after trimming, no control characters — 422
`PF-2002` otherwise) and returns 200 with the updated user
(the `UserResponse` shape). The suspend is one transaction:
status `suspended` + every live session revoked
(`sessions.revoked_at` set — the refresh tokens die, so no
new access token can be minted) + every `queued` job held
(status `held`) + a `user.suspended` audit (actor = the
admin, `after` carries `{status, sessions_revoked,
jobs_held}`, the reason in the audit's `reason`). `POST
/v1/admin/users/{id}/restore` takes no body and returns 200
with the updated user: status `active`, held jobs released
back to `queued` (original `created_at` order — the hold is
a status flip, not a re-queue), `user.restored` audited
(`after` carries `{status: active, jobs_released}`).
Sessions stay revoked on restore — the user logs in again.
Both are idempotent no-ops when the account is already in
the target state (no write, no audit, no second mail).
A suspend cancels any pending deletion: `deleted_at` is
cleared, and the audit's `before` records the prior status +
`deleted_at` — the invariant is `deleted_at` is non-NULL
exactly when status is `deletion_pending`. Only `queued`
jobs are held — a job already running finishes; the Phase 2
intake/claim must treat `held` as "do not start" (a held job
is never claimed, and a restore releases it, so no job is
lost to the hold). The suspension mails the user (P1-091):
the `enforcement-suspension` mail is enqueued in the same
transaction as the suspension — the P1-008 "no suspension
mail is sent" is corrected by this ticket; the mail belongs
to the ladder's second rung, so the P1-090 queue suspend
mails too, and only on a real transition (a no-op suspend
mails nothing). Access: both routes take the `AdminContext`
extractor — a verified non-admin gets 403 `PF-1002`, no
credential gets 401 `PF-1001`, an unknown target gets 404
`PF-2010`. Residual window: the access token already issued
is stateless and stays valid until it expires (≤ 15 min);
the extractor does NOT check status (that check is the
login's, plus the revocation) — the window closes at expiry
and cannot be reopened, because the refresh sessions are
dead and the next login is blocked.

Enforcement ladder (P1-091, FR-C-02): warning →
suspension → termination, one endpoint per rung. `POST
/v1/admin/users/{id}/warn` takes `{"reason": "..."}` (the
P1-008 shape, 1–500 chars) and returns 200 with the user +
the rung that ran (`{"user", "step": "warn", "already",
"sessions_revoked", "jobs_held"}`): the status does not
change; one transaction writes the `user.warned` audit
(`after` carries `{status, warnings}` — the running count)
and enqueues the `enforcement-warning` mail. A warning is
repeatable — each call is a new warning event. Requires an
`active` account (422 otherwise). `POST
/v1/admin/users/{id}/terminate` takes the same body and
returns the same shape with `"step": "terminate"`: one
transaction runs the P1-007 deletion request (status
`deletion_pending`, `deleted_at = now()` — the 30-day
grace) + every live session revoked + every queued job held
+ the `user.terminated` audit (`after` carries `{status:
"deletion_pending", deleted_at, sessions_revoked,
jobs_held}`) + the `enforcement-termination` mail.
Requires a `suspended` account — the ladder is sequential,
an active account cannot be terminated outright (422).
Terminating an already-terminated account is a 200 no-op
(no write, no audit, no mail). The ladder state is derived,
not stored: the rung comes from `users.status` plus the
count of `user.warned` rows (`next_step` in the service —
`active` + 0 warnings → warn, `active` + ≥1 → suspend,
`suspended` → terminate, `deletion_pending` → nothing), so
a suspension through any path composes with the ladder.
Termination is sticky: a terminated account's login is
403 `PF-1004` (`account_terminated`, after a correct
password — a wrong password is still the generic 401, and
the attempt audits `login.failure` with reason
`terminated`); the login does NOT cancel an
admin-initiated termination the way it cancels a
self-requested deletion. Termination does not cancel the
user's subscriptions (billing cancellation is the P1-071
support flow). Access: admin only on both routes
(`AdminUsersWrite` — support 403, a key 403, anonymous
401, unknown user 404).

User search (P1-009, FR-A-01): `GET /v1/admin/users` lists
users in `created_at` order, oldest first (the list is a
keyset, not an offset). `?query=` is a prefix filter,
case-insensitive, on email, display name, or id (a `%`, `_`,
or `\` in the query matches literally, never as a wildcard);
blank or absent lists everything. `?limit=` clamps to
1..=100 (default 20; 0 is a limit, not an error — it clamps
to 1). `?cursor=` is the opaque keyset from the previous
page's `next_cursor`; a tampered cursor is 422 `PF-2002`
(never a silent restart from the first page). Response is
the pagination shape (`{"items": [...], "next_cursor":
"..."}` — `next_cursor` omitted on the last page). Every row
carries `id, email, display_name, role, status,
email_verified_at, tos_version, created_at, updated_at`
plus `plan` (the plan code — the live subscription's plan,
else `free`) and `images_used_today` /
`video_seconds_used_today` (the UTC day's counters, zeros
when the user has used nothing today; the read never creates
the counter row). One query, no N+1 — the plan and the usage
come back in the same rows. Access: the `AdminReadContext`
extractor — admin + support (support is read-only: it may
use the readable admin routes, never a write); a verified
plain user gets 403 `PF-1002`, no credential gets 401
`PF-1001`. Keyset detail: the cursor stores Unix millis
(P0-068) while `created_at` carries microseconds, so the
repo truncates `created_at` to milliseconds on both sides of
the comparison and orders by the truncated key — otherwise
the cursor's own row would be re-included (its microseconds
sit past the truncated millisecond) or a row created in the
same millisecond with a smaller id would be skipped.

Admin jobs list (P1-038, FR-A-06): `GET /v1/admin/jobs`
lists jobs newest first (the same keyset pagination as the
user search — `?limit=` clamps to 1..=100, default 20;
`?cursor=` is the opaque keyset; a tampered cursor is 422
`PF-2002`). `?user_id=` narrows to one owner's jobs;
`?key_id=` narrows to one API key's jobs (the key-scoped
attribution read). Every row carries `id, user_id, key_id,
key_prefix, kind, mode, status, created_at` — `key_prefix`
is the display prefix (`pf_live_…`) of the key that created
the job, and is absent for a web / JWT-created job. The
prefix is the only key material this view ever shows: never
the secret, never its hash. Access: the `AdminReadContext`
extractor — admin + support; a verified plain user gets 403
`PF-1002`, no credential gets 401 `PF-1001`.

Impersonation (P1-010, FR-A-01): `POST
/v1/admin/users/{id}/impersonate` takes `{"reason": "..."}`
(1–500 characters after trimming, no control characters —
422 `PF-2002` otherwise) and returns 200
`{access_token, token_type: "Bearer", expires_in: 900,
impersonator_id, user_id}`. The token is a normal HS256
access token whose claims carry `impersonator_id` (the
admin's id); its `sub` + `role` are the TARGET user's, so it
acts as them on user routes (`GET /v1/me` returns the
target's profile). It lives 15 minutes and has no refresh:
no session row is created behind it, no cookie is set, and
P1-014's refresh must reject it (there is nothing to
rotate). Auto-expiry is the JWT `exp`, enforced by the
extractor with leeway 0 — an expired impersonation token is
401 `PF-1011`, exactly like an expired login token. The
impersonation is audited as `user.impersonated` (actor = the
admin, target = the user, the reason in the audit's `reason`,
`after` carries `{expires_in: 900}`); the token is issued
before the audit insert, so the audit records a token that
was actually handed out (an audit failure returns 500 and
the client never learns the token string). Access: admin
only — the `AdminContext` extractor; support gets 403
`PF-1002` (impersonation is a write), no credential gets
401 `PF-1001`, an unknown target gets 404 `PF-2010`. An
impersonator cannot reach admin endpoints: both admin
guards (`AdminContext` + `AdminReadContext`) reject any
context carrying `impersonator_id` with 403 `PF-1002` —
writes AND reads — so the token cannot be used to suspend
someone, read the admin list, or impersonate someone else.
Any user may be impersonated, including another admin: the
audit is the control, not a restriction the spec does not
name (the guards make it safe for admin endpoints either
way). Impersonation does not bypass the target's suspension
for login (that check is the login's, and this is not a
login).
**Banner contract (the AC "banner requirement
documented"):** any console that uses an impersonation
token MUST render a persistent banner for the whole
session naming both parties ("You are impersonating
<user> as <admin>") and MUST NOT offer admin actions
(the API rejects them anyway). The signal is the token
itself: the console requested it, so it knows — and the
response carries both ids for the banner text. The banner
is a Phase 4 console requirement; this paragraph is the
contract it implements.
**Audit convention for impersonated actions (P1-011's
scope):** when an action is performed under impersonation,
the audit row's `actor_user_id` is the impersonator (the
human who acted) and the `target_id` is the user acted-as —
both ids are already in the standard columns, so no new
convention is needed beyond "the actor is whoever the
`impersonator_id` names". P1-011 proves it on the
audited actions that exist today (profile update) and on
the admin block.
| POST | `/v1/admin/users/{id}/impersonate` | reason; audited; returns 15-min scoped token with `impersonator_id` claim; admin only (support forbidden) |
| GET | `/v1/admin/jobs?user_id=&key_id=` | browse, newest first, cursor pagination; each row shows the creating key's display prefix (`key_prefix`, null for web-created jobs); admin + support |
| POST | `/v1/admin/jobs/{id}/reprocess` · `/cancel` | audited |
| GET | `/v1/admin/dlq?queue=&limit=` | dead-letter queue: quarantined jobs with payload snapshot (P0-078 stub — Phase 4 wires UI) |
| GET/PUT | `/v1/admin/flags` | feature-flag editor |
| GET/PUT | `/v1/admin/plans` | plan/entitlement editor (P1-056, FR-P-01) — GET lists the catalog cheapest first (`{code, amount, currency, stripe_price_id, entitlements}` with the seven parsed entitlement keys; admin + support); PUT is a batch edit (`{"plans": [{code, amount?, currency?, stripe_price_id?, entitlements?}], "remove": [code]}` — absent fields unchanged, a plan in neither list untouched, so an edit never deletes by omission). Validation is 422 `PF-2002` with `field_errors`: entitlements, when present, is the full seven keys (numerics `>= 0`, `lane` `standard`\|`priority`, `features` only `api_keys`/`webhooks`/`batch` with bool values — `priority_lane` is not a map entry, it reads the lane), `amount` is paise `>= 0` (fits `i32`), `currency` is three uppercase letters, a Stripe price id is `price_` + alphanumerics. Free stays ₹0 (its amount must be 0) and takes no Stripe price — both 422s. Unknown codes are 404 `PF-2010`. Removal is 409 `PF-2012` while the plan has any subscription row — live (`trialing`/`active`) or historical (`past_due`/`canceled`, since `plan_id` is `ON DELETE RESTRICT`) — and Free can never be removed (422). The whole PUT applies in one transaction (a blocked removal rolls the updates back); the catalog cache is invalidated after the commit, so the profile, quota pre-check and feature gate see the edit at once; the write is audited as `admin.plans.updated` (target type `plans`, changed codes in `after`). No plan is ever created here — new codes are a seed/migration change (ASSUMPTION-022). |
| GET | `/v1/admin/audit?actor=&action=&target=&from=&to=` | audit query (P1-088, FR-C-03): newest first, cursor-paginated (`{"items": [...], "next_cursor": "..."}`); filters are exact matches combined with AND — `actor` the acting user's id, `action` the dotted action name, `target` the target's id (any target type), `from`/`to` the half-open created-at window `[from, to)` (RFC 3339; a row exactly at `to` belongs to the next window, an inverted window is an empty page, not an error); `limit` clamps 1..=100 (default 20); a tampered cursor, a malformed uuid filter, or a malformed `from`/`to` is 422 `PF-2002`; admin + support, a key or a plain user 403 `PF-1002`, anonymous 401 `PF-1001`; an unknown actor id is an empty page, not a 404; a read writes no audit row (P1-046). No new index — the data-model indexes (`audit_logs(actor_user_id, created_at desc)`, `audit_logs(target_type, target_id)`) already exist. |
| GET | `/v1/admin/abuse-reports` | abuse queue (P1-090, FR-C-06): newest first, cursor-paginated (`{"items": [...], "next_cursor": "..."}`); `?status=` filters to one state (`open` | `reviewing` | `resolved` — an unknown value is 422 `PF-2002`); `?user_id=` filters to reports naming that user (P1-098 — the attestation review queue links here per user; an unknown user is an empty page, not a 404; a malformed uuid is 422 `PF-2002`); `limit` clamps 1..=100 (default 20); a tampered cursor is 422 `PF-2002`; admin + support, a key or a plain user 403 `PF-1002`, anonymous 401 `PF-1001`. Every item carries the SLA pair: `sla_due_at` (`created_at` + 72 h) and `sla_breached` (a resolved report: its `resolved_at` is past the due time; an open or reviewing one: the clock is past it). A read writes no audit row (P1-046). |
| POST | `/v1/admin/abuse-reports/{id}/resolve` | abuse resolve (P1-090, FR-C-06): body `{"action": "start_review" | "reject_job" | "suspend_user" | "dismiss", "reason": "...", "notes"?}` — `reason` required (1–500 chars, the P1-008 shape; the audit carries it verbatim), `notes` optional (1–500 chars, stored on the report). `start_review` picks the report up (open → reviewing); the other three resolve it (`dismissed` | `job_rejected` | `user_suspended`) with `resolved_at` from the DB clock and `resolved_by` the admin. `reject_job` sets the reported job's status to `rejected`; `suspend_user` runs the full P1-008 sequence on the reported user (status `suspended`, sessions revoked, queued jobs held). Every action is audited in the same transaction as the mutation (the AC): `admin.abuse_reports.resolved` for the three terminal actions (`after.action` naming the action), `abuse.report_reviewing` for the pickup, plus `user.suspended` for a suspension. Admin only (support 403, a key 403, anonymous 401). Idempotent: resolving an already-resolved report (or picking up an already-reviewing one) is a 200 with the report as it stands — no write, no audit. An unknown report id is 404 `PF-2010`; an action the report cannot take (`reject_job` with no job, `suspend_user` with no user) is 422 `PF-2002`. |
| GET | `/v1/admin/attestations?flagged=` | attestation review queue (P1-098, FR-C-01): newest first, cursor-paginated (`{"items": [...], "next_cursor": "..."}`); `?flagged=` filters to flagged rows only (`true`), unflagged only (`false`), or all rows (absent — any other value is 422 `PF-2002`); `limit` clamps 1..=100 (default 20); a tampered cursor is 422 `PF-2002`; admin + support, a key or a plain user 403 `PF-1002`, anonymous 401 `PF-1001`. Every item carries the row verbatim plus the velocity flag: `velocity_count` (the user's attestation count in the 24 h window ending at that row's `created_at`), `flagged` (the count exceeds 10), `flag_reasons` (`["velocity"]` when flagged, `[]` otherwise), and `abuse_queue_url` (the abuse queue for that user, `/v1/admin/abuse-reports?user_id=...`, a relative reference). A read writes no audit row (P1-046). Read-model only v1: no resolve/flag action, no writes. |
| GET | `/v1/admin/system` | storage usage, backup status, model registry state |
| POST | `/v1/admin/billing/subscriptions/{id}/cancel` | support cancel (P1-071, FR-P-03) — see below |

Support cancel (P1-071, FR-P-03): `POST /v1/admin/billing/subscriptions/{id}/cancel` cancels a subscription immediately, for the support workflow. Admin only (`admin.billing.write` — support stays read-only per FR-A-07, so support gets 403 `PF-1002`); no credential is 401 `PF-1001`, an API key is 403, an unknown subscription is 404 `PF-2010`. The body is the audited note (`{"reason": "..."}`, 1–500 chars, the P1-008 suspend shape — 422 `PF-2002` otherwise). The row moves to `canceled` NOW through the P1-064 state machine (`trialing`/`active`/`past_due → canceled`; `cancel_at_period_end` cleared, `current_period_end` kept as history) — not at period end like a P1-069 downgrade-to-Free — and a pending scheduled plan change is mooted (closed as `canceled`). The move is audited as `billing.subscription.status_changed` in the same transaction (actor the calling admin, client `"admin"`, reason the note) and the `subscription-canceled` mail goes out. Canceling an already-canceled subscription is a 200 no-op (`changed: false`, no second audit, no second mail). The response carries the ToS policy snippet (`policy`) and the refund guidance (`refund_guidance: {dashboard_url, note}` — the Stripe dashboard URL for the subscription, where support cancels the Stripe subscription too and issues any refund on the latest invoice/payment). No provider call is made: the Stripe subscription is NOT canceled here and no refund is issued (ASSUMPTION-034).
Refund tool stub (P1-108, FR-C-02): `POST /v1/admin/billing/subscriptions/{id}/refund` is the guided checklist for a dashboard refund — admin only (support 403 `PF-1002`, anon 401 `PF-1001`, API key 403); body `{reason}` 1–500 chars (the audited note, 422 otherwise); unknown subscription 404 `PF-2010`; any status may be refunded. The response carries the Stripe dashboard deep-link + note (reused `RefundGuidance` from P1-071), a four-step checklist (all `done: false` — the API cannot know what a human did in the dashboard), and the required fields (values where known, `null` for `amount` / `invoice_or_payment_id` — no provider read is made). One `billing.refund.requested` audit row per call; no state change, no provider call, no mail, no money moved (ADR-0067 / ASSUMPTION-069).
User lookup helper (P1-109, FR-C-02): `GET /v1/admin/users/lookup?email=…` / `?id=…` / `?job_id=…` resolves a user from whatever identifier a support ticket carries — admin + support (`AdminReadContext`, the P1-106 guard; plain user 403 `PF-1002`, API key 403, anon 401 `PF-1001`); exactly one of the three keys (zero or 2+ is 422 `PF-2002`; email must parse as an email, `id` / `job_id` as UUIDs; unknown query keys are 422). The lookup resolves to a user id (`users::by_email` — citext, case-insensitive — `users::by_id`, or `jobs::by_id` → `job.user_id`) and returns the P1-106 view — no second shape, no second secret-exclusion audit. Every lookup audits as `admin.users.lookup` (actor the caller, target the resolved user, after `{lookup_kind, found: true}`) — INCLUDING misses (404 `PF-2010` still writes one row, target `null`, after `{lookup_kind, found: false}`); no raw searched value is stored in the audit row. Denials (401/403) and validation failures (422) audit nothing. No state change, no provider call, no mail (ADR-0068 / ASSUMPTION-070).
Ticket notes (P1-110, FR-C-02): `POST /v1/admin/users/{id}/notes` appends one note to the user's append-only list — admin only (`AdminContext`, `AdminUsersWrite`; support 403 `PF-1002`, anon 401 `PF-1001`, API key 403); body `{body}` 1–2000 chars after trimming, no control characters, unknown keys 422; unknown user 404 `PF-2010`; any status may be noted. The note is `{id (uuidv7), author_id, author_role, body, created_at}` on the app clock, stored in `users.support_notes` (jsonb, migration 20261124210000) — one repo fn appends, no endpoint edits or deletes, and the `users_support_notes_append_only` trigger raises on any UPDATE that drops or rewrites an element. 200 with `{user_id, notes}` (the full list after the append, oldest first). One `admin.users.note_added` audit row in the same transaction (after `{note_id, body_chars}` — no verbatim body); denials and validation failures audit nothing. Support reads the notes through the P1-106 view's sixth section `support_notes` (the lookup carries them too) — there is no second GET route. A support-authored note is NOT this ticket (ADR-0069 / ASSUMPTION-071).

### Abuse & compliance
| Method | Path | Notes |
| --- | --- | --- |
| POST | `/v1/abuse` | public intake (P1-089, FR-C-06): no credential, no account — body `{job_id?, reporter_contact, reason, website?}` → 201 ticket `{id, status: "open", created_at}`. `reporter_contact` is the ack address (normalized); `reason` 1–500 chars (the P1-008 shape); `job_id` optional — absent means a general-abuse report. The `website` field is a honeypot: any non-blank value drops the submission before any work (no row, no audit, no mail, no bucket token) and still answers the same 201 shape with a random id, so a bot cannot tell a drop from a filing. Rate-limited per IP (`abuse-intake` bucket, `PF_RATE_LIMIT_ABUSE_INTAKE_BURST` / `PF_RATE_LIMIT_ABUSE_INTAKE_REFILL_PER_MIN`, default 5/5, keyed by the sha256 of the client IP; Redis down fails open, P0-103) — a trip is 429 `PF-3007` with `Retry-After` + the bucket's `X-RateLimit-*` trio. A named `job_id` that does not exist is 404 `PF-2010` (the `abuse_reports.job_id` FK would reject the insert; a 500 for a wrong id would be a lie — job ids are unguessable UUIDs, so the 404 reveals nothing to a caller who does not already hold the id). A filing writes one `abuse_reports` row + one `abuse.report_filed` audit row (actor none, client `abuse-intake`, `after` carrying the contact's sha256, never the address) + one `abuse-report-ack` outbox row (payload `{report_id}` only; the drain resolves the address from the report row) in one transaction. The ack states the 72 h review target. A deleted job unlinks its reports (`ON DELETE SET NULL`) instead of deleting them. |
| POST | `/v1/jobs/{id}/attestation` | second explicit consent step for gated provenance operations |

## SSE event payloads

```
event: stage   data: {"job_id":"...","stage":"detect","progress":0.34}
event: done    data: {"job_id":"...","status":"succeeded","result_url":"/v1/jobs/{id}/result","gate":"pass"}
event: failed  data: {"job_id":"...","status":"quality_failed","code":"PF-4002","report_url":"..."}
```

## Outbound webhook payloads

`job.completed`, `job.failed`, `quota.exceeded`, `subscription.updated` — same JSON shape as the corresponding API resources plus `event_id` (uuid) for idempotent consumer handling.
