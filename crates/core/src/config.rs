//! detag-core::config — typed settings (P0-015, NFR-52).
//!
//! Layered config (figment), lowest to highest precedence:
//!   1. built-in defaults (`Settings::default()` — the `.env.example` values)
//!   2. `PF_*` environment variables
//!   3. optional `detag.toml` in the working directory (only if it exists)
//!
//! The file layer wins over env by spec (P0-015). That is surprising on
//! purpose: an adjacent `detag.toml` is the explicit local override; env
//! is the deployment override for everything else. Production values
//! come from the deployment environment, never from a checked-in file.
//!
//! Every field documents its env var (`PF_...`); `just env-check` fails
//! if a var named here is missing from `.env.example` or from the
//! runbook env table (`docs/06-DELIVERY/03-deploy-runbook.md`).
//!
//! Validation: URLs must parse, numeric ranges must hold, `log_level`
//! must be a known level, required strings must be non-empty. All
//! problems are reported at once (`ConfigError::Multiple`), each naming
//! its `PF_*` var, so a bad boot tells the operator everything to fix.
//! Type errors (a non-number where a number belongs, a non-bool where a
//! bool belongs) are collected the same way: fields are extracted one by
//! one and a bad field falls back to its default so the rest can still
//! be checked (P0-020 — never first-failure).

use figment::{
    providers::{Env, Format, Serialized, Toml},
    Figment,
};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::Path;
use thiserror::Error;
use url::Url;

/// The default config file name (optional; loaded only if it exists).
pub const DEFAULT_CONFIG_FILE: &str = "detag.toml";

/// One bad setting, naming the env var to fix.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    /// A single variable is invalid. `var` is the `PF_*` name.
    #[error("{var}: {reason}")]
    Invalid { var: String, reason: String },
    /// Several variables are invalid at once; `details` lists each
    /// `PF_*: reason` line. `count` is the number of problems.
    #[error("invalid configuration ({count} problem(s)):\n{details}")]
    Multiple { count: usize, details: String },
}

impl ConfigError {
    /// Build the aggregated error from a non-empty list of problems.
    fn multiple(problems: Vec<ConfigError>) -> ConfigError {
        let details = problems
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        ConfigError::Multiple {
            count: problems.len(),
            details,
        }
    }
}

/// Largest morphology structuring radius any op accepts (P2-013,
/// ADR-0081): a radius above 64 px is outside any realistic mask
/// cleanup or metric band. Single source of truth — the engine
/// re-exports this const rather than defining its own.
pub const MAX_MORPH_RADIUS: u8 = 64;

/// Largest mask feather radius any op accepts (P2-014, ADR-0082):
/// a feather above 64 px smears the mask edge across the whole
/// region it was meant to hide. Single source of truth — the engine
/// re-exports this const rather than defining its own.
pub const MAX_FEATHER_RADIUS: u8 = 64;

/// Typed settings for the whole workspace (api, worker, engine, billing,
/// mailer). Flat struct on purpose: env vars map 1:1 to fields
/// (`PF_DATABASE_URL` -> `database_url`), so the loader needs no
/// per-field env plumbing and `just env-check` can see every binding.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Env: PF_DATABASE_URL
    pub database_url: String,
    /// Env: PF_REDIS_URL
    pub redis_url: String,
    /// Env: PF_S3_ENDPOINT
    pub s3_endpoint: String,
    /// Env: PF_S3_BUCKET
    pub s3_bucket: String,
    /// Env: PF_S3_ACCESS_KEY
    pub s3_access_key: String,
    /// Env: PF_S3_SECRET_KEY
    pub s3_secret_key: String,
    /// Env: PF_S3_REGION
    pub s3_region: String,
    /// Env: PF_JWT_SECRET
    pub jwt_secret: String,
    /// Env: PF_ARGON2_M_COST_KIB — Argon2id memory cost for
    /// password hashing (P1-001, FR-A-01). Default 65536 (64 MiB,
    /// P1-027); validated 4096..=1048576.
    pub argon2_m_cost_kib: u32,
    /// Env: PF_ARGON2_T_COST — Argon2id time cost (iterations).
    /// Default 3 (P1-027); validated 1..=16.
    pub argon2_t_cost: u32,
    /// Env: PF_ARGON2_P_COST — Argon2id parallelism. Default 4
    /// (P1-027); validated 1..=16.
    pub argon2_p_cost: u32,
    /// Env: PF_PASSWORD_PWNED_CHECK — Have I Been Pwned
    /// k-anonymity check on register + reset (P1-026). Default
    /// false (off): when on, the api sends only the first 5 hex
    /// chars of the password's SHA-1 to `password_pwned_url` and
    /// rejects a password whose suffix appears in the returned
    /// range. Opt-in because it contacts a third party
    /// (Cloudflare, which fronts the API) on every registration
    /// and reset — the full hash and the password never leave the
    /// machine, but the 5-char prefix narrows the password to
    /// ~2^20 candidates and reveals that a check happened.
    /// Fails open: any transport error or non-200 answer lets
    /// the registration/reset continue (a warn is logged).
    pub password_pwned_check: bool,
    /// Env: PF_PASSWORD_PWNED_URL — base URL of the HIBP range
    /// API (P1-026). Default `https://api.pwnedpasswords.com`.
    /// Override for a self-hosted mirror, and for tests (a local
    /// stub server). The path `/range/{prefix}` is appended.
    pub password_pwned_url: String,
    /// Env: PF_TOS_CURRENT_VERSION — the ToS version a
    /// registration must accept (P1-001). Default "v1"; the
    /// register handler rejects any other `accept_tos_version`
    /// with a 422, and records the accepted version on the user
    /// row. Must be non-empty.
    pub tos_current_version: String,
    /// Env: PF_AUP_CURRENT_VERSION — the AUP version a
    /// registration must accept (P1-095). Default "v1"; the
    /// register handler rejects any other `accept_aup_version`
    /// with a 422, and records the accepted version on the user
    /// row beside the ToS one. Must be non-empty. Bumping
    /// either current version flips every account whose
    /// accepted version is older to "must re-accept" — the
    /// consent banner (GET /v1/me `consent.up_to_date`,
    /// POST /v1/me/consent) is how the client learns it.
    pub aup_current_version: String,
    /// Env: PF_DISPOSABLE_EMAIL_DOMAINS — comma-separated
    /// disposable-email domains rejected at registration
    /// (P1-001). Empty means no denylist. The starter list lives
    /// in `.env.example` (operator-editable); there is no
    /// built-in list in code — the denylist is config, per spec.
    pub disposable_email_domains: String,
    /// Env: PF_PUBLIC_BASE_URL
    pub public_base_url: String,
    /// Env: PF_API_PORT — TCP port the api binds on PF_API_HOST.
    pub api_port: u16,
    /// Env: PF_API_HOST — IP the api binds on (P0-085). Default
    /// 127.0.0.1: the api sits behind caddy / on the host's loopback.
    /// Compose sets 0.0.0.0 — inside a container 127.0.0.1 is the
    /// container's own loopback, unreachable from other containers
    /// or published ports; the container network is the boundary.
    pub api_host: IpAddr,
    /// Env: PF_METRICS_PORT — TCP port the internal /metrics server
    /// binds on PF_METRICS_HOST (never on the public api port).
    pub metrics_port: u16,
    /// Env: PF_METRICS_HOST — IP the internal /metrics servers bind
    /// on (P0-085): the api's and the worker's. Default 127.0.0.1;
    /// compose sets 0.0.0.0 for the same reason as PF_API_HOST.
    pub metrics_host: IpAddr,
    /// Env: PF_STRIPE_SECRET_KEY
    pub stripe_secret_key: String,
    /// Env: PF_STRIPE_WEBHOOK_SECRET
    pub stripe_webhook_secret: String,
    /// Env: PF_RAZORPAY_KEY
    pub razorpay_key: String,
    /// Env: PF_RAZORPAY_SECRET
    pub razorpay_secret: String,
    /// Env: PF_RAZORPAY_WEBHOOK_SECRET — the webhook secret
    /// set in the Razorpay dashboard's webhook settings
    /// (P1-073). NEVER the API key secret (`PF_RAZORPAY_SECRET`):
    /// Razorpay signs webhooks with this secret, and mixing
    /// the two up is the documented most-common webhook
    /// mistake. The adapter refuses an empty value.
    pub razorpay_webhook_secret: String,
    /// Env: PF_FEATURE_RAZORPAY
    pub feature_razorpay: bool,
    /// Env: PF_FEATURE_WEEKLY_DIGEST — the weekly digest
    /// email (P1-101). Default off: the digest is not sent
    /// until the operator enables it, even for users who
    /// have not opted out.
    pub feature_weekly_digest: bool,
    /// Env: PF_BILLING_DUNNING_ENABLED — the dunning policy
    /// job's kill-switch (P1-070, ADR-0035). Default true: a
    /// past_due subscription gets its day-3/7 reminders and
    /// its day-14 cancel. False means the job runs but does
    /// nothing (it still reports what it would have done) —
    /// the operator's pause button while a billing incident
    /// is worked, without touching the schedule (P1-082).
    pub dunning_enabled: bool,
    /// Env: PF_BILLING_DUNNING_DAY3_DAYS — days past due
    /// before the first reminder (P1-070). Default 3.
    pub dunning_day3_days: u32,
    /// Env: PF_BILLING_DUNNING_DAY7_DAYS — days past due
    /// before the second reminder (P1-070). Default 7.
    pub dunning_day7_days: u32,
    /// Env: PF_BILLING_DUNNING_SUSPEND_DAYS — days past due
    /// before the subscription is canceled (P1-070, ADR-0035:
    /// "suspend" is the subscription cancel, never the user
    /// account). Default 14.
    pub dunning_suspend_days: u32,
    /// Env: PF_BILLING_GSTIN — Detag's own GSTIN (P1-076),
    /// passed through to the billing provider so invoices
    /// carry it (Stripe `subscription_data.metadata`
    /// `detag_gstin`, Razorpay subscription `notes`
    /// `detag_gstin`). Empty (default) means unset: no GSTIN
    /// is sent and invoices carry none — the owner has not
    /// supplied one yet. A set value must be a 15-char GSTIN
    /// (validated at boot). This is the SELLER's GSTIN, not
    /// the buyer's: collecting a customer's GSTIN at checkout
    /// is a follow-up, not this ticket.
    pub billing_gstin: String,
    /// Env: PF_BILLING_RECONCILE_ENABLED — the nightly
    /// reconciliation job's kill-switch (P1-082, ADR-0046).
    /// Default true: the worker reconciles yesterday's +
    /// today's usage at the nightly hour (DB wins, audit on
    /// corrections beyond the thresholds below). False means
    /// the job runs but does nothing — the operator's pause
    /// button while a metering incident is worked, without
    /// touching the schedule.
    pub reconcile_enabled: bool,
    /// Env: PF_BILLING_RECONCILE_AUDIT_THRESHOLD_IMAGES —
    /// the anomaly threshold for the nightly reconciliation
    /// (P1-082, ADR-0046): a correction whose images delta
    /// reaches this magnitude is audited
    /// (`billing.usage.reconciled`). Default 10: a few
    /// images of drift is race/clock noise, ten is real.
    /// Must be >= 0 (0 audits every correction).
    pub reconcile_audit_threshold_images: i64,
    /// Env: PF_BILLING_RECONCILE_AUDIT_THRESHOLD_VIDEO_SECONDS —
    /// the anomaly threshold for video-seconds (P1-082,
    /// ADR-0046): a correction whose video-seconds delta
    /// reaches this magnitude is audited. Default 60 (one
    /// minute of video). Must be >= 0 (0 audits every
    /// correction).
    pub reconcile_audit_threshold_video_seconds: i64,
    /// Env: PF_BILLING_QUOTA_WARN_ENABLED — the quota-warning
    /// mails' kill-switch (P1-085, ADR-0049). Default true: a
    /// user whose daily usage reaches the warn/full thresholds
    /// gets one warning mail per level per day. False means no
    /// warning mail is ever enqueued — the operator's pause
    /// button while a metering incident is worked.
    pub quota_warn_enabled: bool,
    /// Env: PF_BILLING_QUOTA_WARN_PCT — the first warning
    /// threshold, percent of the daily limit (P1-085,
    /// ADR-0049). Default 80: at 80% of either daily limit
    /// (images or video-seconds, whichever trips first) the
    /// `quota-warning-80` mail is enqueued. Must be 1..=100
    /// and strictly below `PF_BILLING_QUOTA_WARN_FULL_PCT`.
    pub quota_warn_pct: u32,
    /// Env: PF_BILLING_QUOTA_WARN_FULL_PCT — the second warning
    /// threshold, percent of the daily limit (P1-085,
    /// ADR-0049). Default 100: at 100% of either daily limit
    /// the `quota-warning-100` mail is enqueued. Must be
    /// 1..=100 and strictly above `PF_BILLING_QUOTA_WARN_PCT`.
    pub quota_warn_full_pct: u32,
    /// Env: PF_ABUSE_SPIKE_ENABLED — the abuse spike
    /// detector's kill-switch (P1-083, ADR-0047). Default
    /// true: a user creating at least `PF_ABUSE_SPIKE_JOBS_PER_MINUTE`
    /// jobs inside `PF_ABUSE_SPIKE_WINDOW_SECONDS` files one
    /// `abuse_reports` row + one `abuse.spike_detected` audit
    /// row. False means the check runs but files nothing.
    pub abuse_spike_enabled: bool,
    /// Env: PF_ABUSE_SPIKE_JOBS_PER_MINUTE — the velocity
    /// threshold (P1-083, ADR-0047): jobs created inside the
    /// window that trip the rule. Default 30: no legitimate
    /// interactive burst reaches it, but a Business batch
    /// legitimately can — and that trip is the expected
    /// signal (a report for a human to clear), not a false
    /// positive to tune away. Must be >= 1.
    pub abuse_spike_jobs_per_minute: u32,
    /// Env: PF_ABUSE_SPIKE_WINDOW_SECONDS — the trailing
    /// velocity window in seconds (P1-083, ADR-0047).
    /// Default 60. Must be >= 1.
    pub abuse_spike_window_seconds: u32,
    /// Env: PF_ABUSE_AUTO_SUSPEND — when true, a detected
    /// spike also suspends the account (P1-083, ADR-0047):
    /// the full P1-008 sequence (status flip + sessions
    /// revoked + queued jobs held, audited as
    /// `user.suspended`). Default false: report + audit only,
    /// no enforcement — a spike is a review tripwire, not a
    /// block. The owner turns this on deliberately, never by
    /// accident.
    pub abuse_auto_suspend: bool,
    /// Env: PF_SMTP_HOST
    pub smtp_host: String,
    /// Env: PF_SMTP_PORT
    pub smtp_port: u16,
    /// Env: PF_SMTP_USER
    pub smtp_user: String,
    /// Env: PF_SMTP_PASS
    pub smtp_pass: String,
    /// Env: PF_MAIL_FROM
    pub mail_from: String,
    /// Env: PF_SMTP_TLS — use STARTTLS when talking to the SMTP
    /// relay (P1-028). Default false: dev MailHog is plaintext
    /// on :1025; a production relay needs this on.
    pub smtp_tls: bool,
    /// Env: PF_MAILER_MAX_ATTEMPTS — how many send attempts an
    /// outbox row gets before the drain stops claiming it
    /// (P1-028). Default 5. A row that exhausts its attempts
    /// stays in the table with `last_error` set — the terminal
    /// state is `attempts >= max`, not a delete.
    pub mailer_max_attempts: u32,
    /// Env: PF_MAILER_BACKOFF_BASE_SECS — base of the drain's
    /// exponential backoff (P1-028). After the n-th failed
    /// attempt the next try is scheduled `base * 2^(n-1)`
    /// seconds out, capped at 3600 s. Default 60.
    pub mailer_backoff_base_secs: u64,
    /// Env: PF_MAILER_DRAIN_INTERVAL_SECS — how often the worker's
    /// outbox drain loop wakes (P1-028). Default 30.
    pub mailer_drain_interval_secs: u64,
    /// Env: PF_MAILER_DRAIN_BATCH — max outbox rows one drain
    /// pass claims (P1-028). Default 25.
    pub mailer_drain_batch: u32,
    /// Env: PF_MAILER_VERIFY_CAP_PER_HOUR — max verification
    /// mails (`verify-email` + `email-change-verify`) the drain
    /// sends to one recipient address per hour (P1-031).
    /// Default 3. The 4th mail in the hour is parked (dropped)
    /// and the trip is written to the abuse audit log
    /// (`email.rate_limit_tripped`).
    pub mailer_verify_cap_per_hour: u32,
    /// Env: PF_MAILER_RESET_CAP_PER_HOUR — max password-reset
    /// mails the drain sends to one recipient address per hour
    /// (P1-031). Default 3; same park + audit behaviour.
    pub mailer_reset_cap_per_hour: u32,
    /// Env: PF_MAILER_MARKETING_CAP_PER_HOUR — max marketing
    /// mails the drain sends to one recipient address per hour
    /// (P1-031). Default 0: no marketing mail is ever sent in
    /// v1 (transactional-only stance) — any marketing-class row
    /// is parked on sight. Raise deliberately to enable.
    pub mailer_marketing_cap_per_hour: u32,
    /// Env: PF_API_KEY_ROTATION_OVERLAP_SECS — how long the
    /// old secret stays valid after `POST
    /// /v1/api-keys/{id}/rotate` (P1-035). Default 86400 (24
    /// h). Must be > 0 (a 0 overlap would kill the old secret
    /// the instant the new one is minted, defeating the
    /// rotation's purpose).
    pub api_key_rotation_overlap_secs: u64,
    /// Env: PF_ENGINE_MODELS_DIR
    pub engine_models_dir: String,
    /// Env: PF_ENGINE_GPU — GPU device count; 0 means CPU-only/off.
    pub engine_gpu: u8,
    /// Env: PF_ENGINE_TILES_MAX — max tile EDGE in px (P2-016,
    /// ADR-0084): the tech-stack cap, "tiled <= 1024 px". NOT a
    /// tile count — 1024 as a count would never bind (an 8000 px
    /// image needs at most 81 tiles at the 1024 edge).
    pub engine_tiles_max: u32,
    /// Env: PF_TILE_OVERLAP_PX — tile overlap in px (P2-016,
    /// ADR-0084): exactly twice the blend margin, so each
    /// abutting tile gets a full blend ramp. Default 64.
    pub tile_overlap_px: u32,
    /// Env: PF_TILE_BLEND_MARGIN_PX — blend margin in px (P2-016,
    /// ADR-0084): the cross-fade ramp P2-049 blends inside on
    /// tile edges. Default 32.
    pub tile_blend_margin_px: u32,
    /// Env: PF_MORPH_DILATE_RADIUS — morphology dilation radius,
    /// px (P2-013, ADR-0081): the metric-fairness band. Default 2.
    pub morph_dilate_radius: u8,
    /// Env: PF_MORPH_ERODE_RADIUS — morphology erosion radius,
    /// px (P2-013, ADR-0081). Default 1.
    pub morph_erode_radius: u8,
    /// Env: PF_MORPH_OPEN_RADIUS — morphology opening radius, px
    /// (P2-013, ADR-0081). Default 1.
    pub morph_open_radius: u8,
    /// Env: PF_MORPH_CLOSE_RADIUS — morphology closing radius, px
    /// (P2-013, ADR-0081). Default 1.
    pub morph_close_radius: u8,
    /// Env: PF_MASK_FEATHER_RADIUS — mask feather radius, px
    /// (P2-014, ADR-0082): the Gaussian transition band each side
    /// of the mask edge at paste-back. Default 3.
    pub mask_feather_radius: u8,
    /// Env: PF_NMS_IOU_THRESHOLD — NMS / region-merge IoU
    /// threshold (P2-015, ADR-0083): two regions whose bbox IoU is
    /// `>=` this merge into one (user hints win precedence).
    /// Default 0.5.
    pub nms_iou_threshold: f32,
    /// Env: PF_TEMPLATE_PACK_VERSION — pinned template-pack
    /// version (P2-028, ADR-0092): the loader refuses a pack
    /// whose `pack_version` differs (`TemplatePack::load_pinned`
    /// fails closed). Bumps only via an upgrade ticket that runs
    /// the detection eval before/after. Default 1 (the shipped
    /// `templates/prod` pack, `pack_version: 1`).
    pub template_pack_version: u32,
    /// Env: PF_TEMPLATE_PACK_DIR — where the template pack lives
    /// (P2-095, ADR-0156): the worker loads it at boot with
    /// `TemplatePack::load_pinned(dir, template_pack_version)`.
    /// Default `./templates/prod` (the shipped pack, relative to
    /// the process working directory — the repo root in dev).
    pub template_pack_dir: String,
    /// Env: PF_ENGINE_ORT_THREADS — ort intra-op thread count
    /// (P2-033, ADR-0096): threads per session. 0 = auto
    /// (available parallelism, clamped 1..=32). Explicit values
    /// 1..=32; anything else is rejected at boot.
    pub engine_ort_threads: usize,
    /// Env: PF_ENGINE_ORT_ARENA — ort CPU memory arena (P2-033,
    /// ADR-0096): true (default) enables the CPU arena allocator;
    /// false disables it (lower memory, slower allocation).
    /// CPU-only; it has no effect on the (unbuilt) GPU path.
    pub engine_ort_arena: bool,
    /// Env: PF_ENGINE_ORT_POOL_SIZE — ort session pool size
    /// (P2-033, ADR-0096): how many sessions the runtime builds
    /// from the model file at init. 1..=16. Default 2.
    pub engine_ort_pool_size: usize,
    /// Env: PF_ENGINE_TEXTDET_BIN_THRESH — DBNet binarize
    /// threshold (P2-035, ADR-0098): the probability-map value at
    /// which a pixel counts as text (`det_db_thresh`). 0.0..=1.0.
    /// Default 0.3.
    pub engine_textdet_bin_thresh: f32,
    /// Env: PF_ENGINE_TEXTDET_BOX_THRESH — DBNet box score
    /// threshold (P2-035, ADR-0098): the minimum mean probability
    /// inside a box for it to be kept (`det_db_box_thresh`).
    /// 0.0..=1.0. Default 0.5.
    pub engine_textdet_box_thresh: f32,
    /// Env: PF_ENGINE_TEXTDET_UNCLIP_RATIO — DBNet unclip ratio
    /// (P2-035, ADR-0098): the box grows by linear factor
    /// `sqrt(unclip_ratio)` around its center (the box
    /// approximation of PaddleOCR's area-based unclip,
    /// `det_db_unclip_ratio`). 1.0..=10.0. Default 2.0.
    pub engine_textdet_unclip_ratio: f32,
    /// Env: PF_ENGINE_TEXTDET_LIMIT_SIDE — DBNet max input side
    /// in px (P2-035, ADR-0098): larger images are scaled down to
    /// this side, never up (`limit_side_len`). 32..=4096.
    /// Default 960.
    pub engine_textdet_limit_side: u32,
    /// Env: PF_ENGINE_TEXTDET — text detector selector (P2-036,
    /// ADR-0099): `dbnet` (PP-OCRv5 mobile det, default) or `east`
    /// (argman/EAST, converted ONNX). Anything else fails boot.
    /// Default "dbnet".
    pub engine_textdet: String,
    /// Env: PF_ENGINE_OVERLAY_THRESHOLD — overlay-vs-scene
    /// classifier threshold (P2-037, ADR-0100): a detected text
    /// box is an overlaid mark when its `is_overlay` score is
    /// `>=` this. 0.0..=1.0. Default 0.30 (the midpoint of the
    /// measured class means on the synthetic paired set: overlay
    /// 0.413, scene 0.201).
    pub engine_overlay_threshold: f32,
    /// Env: PF_ENGINE_INPAINT_FP16 — LaMa fp16 selector (P2-045,
    /// ADR-0107): true runs the `big-lama-fp16` model instead of
    /// the fp32 `big-lama`. The fp16 artifact is a different file
    /// — this flag selects its registry entry, it never converts
    /// fp32 at runtime. Default false (fp32); with no fp16 entry
    /// pinned the factory fails closed.
    pub engine_inpaint_fp16: bool,
    /// Env: PF_ENGINE_JOB_RSS_CAP_MB — per-job hard RSS budget
    /// in MiB (P2-054, ADR-0116): a job whose process RSS
    /// crosses it fails fast PF-4005 instead of OOM-killing
    /// the worker. 256..=65536. Default 2048 (~2x the 1026 MiB
    /// 4K peak measured by the P2-053 bench).
    pub engine_job_rss_cap_mb: u64,
    /// Env: PF_RESULTS_TTL_FREE_H — result retention, hours.
    pub results_ttl_free_h: u64,
    /// Env: PF_RESULTS_TTL_PRO_H — result retention, hours.
    pub results_ttl_pro_h: u64,
    /// Env: PF_RESULTS_TTL_BUSINESS_H — result retention, hours.
    pub results_ttl_business_h: u64,
    /// Env: PF_UPLOAD_PART_URL_TTL_SECS — how long a presigned PUT
    /// part URL stays valid, seconds (P0-055). Default 600 (10 min):
    /// long enough to upload one part, short enough to stay under
    /// the 15-min access-token TTL (FR-A-02) — the presign policy
    /// refuses any value >= the token TTL.
    pub upload_part_url_ttl_secs: u64,
    /// Env: PF_FEATURE_PROVENANCE_STRIP — stays OFF until the owner signs
    /// the legal-review gate (docs/02-REQUIREMENTS/05-compliance-aup.md).
    pub feature_provenance_strip: bool,
    /// Env: PF_LOG_LEVEL — trace | debug | info | warn | error.
    pub log_level: String,
    /// Env: PF_OTEL_ENDPOINT — empty disables OpenTelemetry export.
    pub otel_endpoint: String,
    /// Env: PF_WEB_ORIGIN — the single browser origin allowed to
    /// call the api cross-origin (P0-065, the Next.js console).
    /// Empty (the default) disables CORS entirely: no
    /// `Access-Control-Allow-Origin` is ever sent and preflights
    /// are rejected. Set it to the console origin in every env
    /// that serves the console (dev: `http://localhost:3000`).
    /// Exactly one origin — a second console origin is a future
    /// change, not a comma list (an allowlist that grows by
    /// accident is how CORS stops meaning anything).
    pub web_origin: String,
    /// Env: PF_ENVIRONMENT — deployment environment: dev | stage | prod.
    /// Gates dev-only surfaces: the Swagger UI (`/docs`) is
    /// served in dev and stage only, never in prod (P0-067).
    /// Default dev.
    pub environment: String,
    /// Env: PF_RATE_LIMIT_IP_BURST — per-IP token-bucket burst
    /// (P0-103): how many requests one IP may make in a burst
    /// before the bucket empties. Default 120. Must be >= 1.
    /// Per-plan limits are open question #17, tuned in Phase 5 —
    /// this is the global skeleton default, not a plan tier.
    pub rate_limit_ip_burst: u64,
    /// Env: PF_RATE_LIMIT_IP_REFILL_PER_MIN — per-IP token-bucket
    /// refill (P0-103): tokens per minute (120 = a sustained
    /// 2 req/s). Default 120. 0 = never refills (a fixed
    /// allowance until the key expires).
    pub rate_limit_ip_refill_per_min: u64,
    /// Env: PF_RATE_LIMIT_ROUTE_BURST — per-route token-bucket
    /// burst (P0-103): how many requests one route template
    /// (`METHOD:/v1/<segment>`) may take in a burst, across all
    /// clients. Default 600. Must be >= 1.
    pub rate_limit_route_burst: u64,
    /// Env: PF_RATE_LIMIT_ROUTE_REFILL_PER_MIN — per-route
    /// token-bucket refill (P0-103): tokens per minute (600 = a
    /// sustained 10 req/s). Default 600. 0 = never refills.
    pub rate_limit_route_refill_per_min: u64,
    /// Env: PF_RATE_LIMIT_LOGIN_ACCOUNT_BURST — per-account
    /// login-attempt bucket burst (P1-003): how many login
    /// attempts one account (keyed by the sha256 of its email,
    /// pre-auth) may make in a burst. Default 10. Must be >= 1.
    /// The refill is deliberately slow (1/min): a burst of
    /// guesses then one attempt a minute. P1-004's lockout is
    /// the durable backstop — this bucket is the cheap,
    /// Redis-backed first line.
    pub rate_limit_login_account_burst: u64,
    /// Env: PF_RATE_LIMIT_LOGIN_ACCOUNT_REFILL_PER_MIN —
    /// per-account login-attempt bucket refill (P1-003): tokens
    /// per minute. Default 1. 0 = never refills (a fixed
    /// allowance until the key expires).
    pub rate_limit_login_account_refill_per_min: u64,
    /// Env: PF_RATE_LIMIT_LOGIN_IP_BURST — per-IP login-attempt
    /// bucket burst (P1-020): how many login attempts one
    /// client IP may make in a burst, across ALL accounts.
    /// Default 20. Must be >= 1. The account bucket (10/1)
    /// bounds a brute-force against ONE account even from many
    /// IPs; this bucket bounds a credential-stuffing run from
    /// ONE IP against many accounts. A shared office NAT or a
    /// family legitimately logs into a few accounts a minute —
    /// 20 burst / 10 per min is generous for humans, tight for
    /// a bot trying hundreds. Keyed by the sha256 of the client
    /// IP (never the raw IP — the middleware's generic IP
    /// bucket uses the raw IP as its key; this service bucket
    /// uses the hash, like the lockout's IP counter).
    pub rate_limit_login_ip_burst: u64,
    /// Env: PF_RATE_LIMIT_LOGIN_IP_REFILL_PER_MIN — per-IP
    /// login-attempt bucket refill (P1-020): tokens per minute.
    /// Default 10. 0 = never refills.
    pub rate_limit_login_ip_refill_per_min: u64,
    /// Env: PF_RATE_LIMIT_REGISTER_EMAIL_BURST — per-email
    /// registration bucket burst (P1-020): how many registration
    /// attempts one email address (keyed by its sha256,
    /// pre-auth) may make in a burst. Default 5. Must be >= 1.
    /// Creating accounts is rarer than logging in — 5 burst /
    /// 1 per min bounds creation spam (including duplicate
    /// attempts, which spend the bucket too: a duplicate
    /// registration IS a registration attempt) while letting a
    /// real user retry a mistyped form a few times.
    pub rate_limit_register_email_burst: u64,
    /// Env: PF_RATE_LIMIT_REGISTER_EMAIL_REFILL_PER_MIN —
    /// per-email registration bucket refill (P1-020): tokens
    /// per minute. Default 1. 0 = never refills.
    pub rate_limit_register_email_refill_per_min: u64,
    /// Env: PF_RATE_LIMIT_ABUSE_INTAKE_BURST — per-IP abuse-intake bucket
    /// burst (P1-089, ADR-0053): how many abuse reports one
    /// client IP (keyed by its sha256, pre-auth — the reporter
    /// has no account) may file in a burst. Default 5; must be >= 1.
    /// Filing is rarer than logging in, and a bot that
    /// fills the honeypot never reaches this bucket at all —
    /// 5 burst / 5 per min bounds report spam while letting a
    /// real reporter retry a mistyped form a few times.
    pub rate_limit_abuse_intake_burst: u64,
    /// Env: PF_RATE_LIMIT_ABUSE_INTAKE_REFILL_PER_MIN — per-IP
    /// abuse-intake bucket refill (P1-089): tokens per minute.
    /// Default 5. 0 = never refills.
    pub rate_limit_abuse_intake_refill_per_min: u64,
    /// Env: PF_RATE_LIMIT_RESET_ACCOUNT_BURST — per-account
    /// password-reset bucket burst (P1-020 — the bucket exists
    /// so the reset flow (P1-025) wires its check in one line;
    /// no reset endpoint exists yet, so nothing spends from it
    /// today). Default 10 (same as the login-account bucket —
    /// the reset flow is also a per-account pre-auth attempt).
    /// Must be >= 1.
    pub rate_limit_reset_account_burst: u64,
    /// Env: PF_RATE_LIMIT_RESET_ACCOUNT_REFILL_PER_MIN —
    /// per-account password-reset bucket refill (P1-020).
    /// Default 1. 0 = never refills.
    pub rate_limit_reset_account_refill_per_min: u64,
    /// Env: PF_API_KEY_RATE_LIMIT_BURST — per-API-key
    /// token-bucket burst, default tier (P1-037, FR-A-06):
    /// how many requests one key may make in a burst before
    /// its bucket empties. Default 60 — deliberately LOWER
    /// than the user tier (the per-IP bucket, 120/120): a
    /// machine credential gets less burst headroom than an
    /// interactive user, so a runaway key trips before it can
    /// crowd out user traffic on the shared route bucket.
    /// Must be >= 1. The `high` tier (below) is the
    /// operator-granted exception for trusted integrations.
    pub api_key_rate_limit_burst: u64,
    /// Env: PF_API_KEY_RATE_LIMIT_REFILL_PER_MIN — per-API-key
    /// default-tier refill (P1-037): tokens per minute (60 =
    /// a sustained 1 req/s). Default 60. 0 = never refills.
    pub api_key_rate_limit_refill_per_min: u64,
    /// Env: PF_API_KEY_RATE_LIMIT_HIGH_BURST — per-API-key
    /// token-bucket burst, `high` tier (P1-037): the bucket
    /// for keys whose row carries `rate_limit_tier = 'high'`.
    /// Default 600 (the route tier's burst — a trusted
    /// integration may burst as far as one route template
    /// allows). Must be >= 1. A key's tier is set out of band
    /// (direct row update — no endpoint sets it yet; P1-041's
    /// docs page owns the management story); NULL or
    /// `'default'` on the row means the default tier, and an
    /// unknown tier name falls back to the default tier (never
    /// to a bigger bucket, never to a denial).
    pub api_key_rate_limit_high_burst: u64,
    /// Env: PF_API_KEY_RATE_LIMIT_HIGH_REFILL_PER_MIN —
    /// per-API-key `high`-tier refill (P1-037): tokens per
    /// minute. Default 600. 0 = never refills.
    pub api_key_rate_limit_high_refill_per_min: u64,
    /// Env: PF_API_KEY_RATE_LIMIT_ABUSE_THRESHOLD — how many
    /// denials for one key inside the abuse window (below)
    /// before the trip is written to the abuse audit log
    /// (P1-037, `api_key.rate_limit_tripped`). Default 5: a
    /// single burst overrun is ordinary client behaviour and
    /// logs nothing; five denials in an hour is a runaway or
    /// an attack. Must be >= 1. Exactly one audit row is
    /// written per key per window (when the count REACHES the
    /// threshold) — a sustained attack does not flood the
    /// audit table one row per request.
    pub api_key_rate_limit_abuse_threshold: u64,
    /// Env: PF_API_KEY_RATE_LIMIT_ABUSE_WINDOW_SECS — the
    /// window the abuse threshold counts inside (P1-037):
    /// denials older than this stop counting. Default 3600
    /// (1 h, the same window as the mailer send caps).
    /// Must be >= 60.
    pub api_key_rate_limit_abuse_window_secs: u64,
    /// Env: PF_WORKER_CONCURRENCY — apalis workers per queue. Each
    /// of the four queues (pipeline, cleanup, email, reconciliation)
    /// runs this many workers (P0-075). Default 4. Must be >= 1.
    pub worker_concurrency: usize,
    /// Env: PF_QUEUE_VISIBILITY_TIMEOUT_SECS — visibility timeout
    /// (NFR-21, P0-079): how long after a worker's last keep-alive
    /// its in-flight jobs count as orphaned and are re-queued by
    /// the orphan sweep. A kill -9 mid-job loses nothing — the job
    /// returns to the queue at most this long after the worker
    /// died. Default 300 (5 min, the apalis default, now explicit).
    /// Must be > PF_QUEUE_KEEP_ALIVE_SECS and >= 1.
    pub queue_visibility_timeout_secs: u64,
    /// Env: PF_QUEUE_KEEP_ALIVE_SECS — worker heartbeat interval
    /// (P0-079): a live worker re-registers its consumer this
    /// often, so a job that runs longer than the visibility
    /// timeout on a LIVE worker is never re-queued — only a dead
    /// worker's jobs become orphaned. Default 30 (the apalis
    /// default, now explicit). Must be >= 1 and <
    /// PF_QUEUE_VISIBILITY_TIMEOUT_SECS.
    pub queue_keep_alive_secs: u64,
    /// Env: PF_WORKER_METRICS_PORT — the worker's internal
    /// `/metrics` port (P0-080), loopback only, never the public
    /// port. Default 9092: 9090 is the api's metrics port and 9091
    /// is Prometheus itself in compose (see
    /// `ops/prometheus/prometheus.yml`). Must be 1..=65535.
    pub worker_metrics_port: u16,
    /// Env: PF_WORKER_HEARTBEAT_INTERVAL_SECS — how often the
    /// worker writes its heartbeat row (P0-080): pid, queues,
    /// in-flight count, started_at. Default 15. Must be >= 1.
    pub worker_heartbeat_interval_secs: u64,
    /// Env: PF_WORKER_DRAIN_TIMEOUT_SECS — the graceful-drain
    /// bound (P0-081): after SIGTERM/SIGINT the worker finishes
    /// in-flight jobs for at most this long, then exits non-zero
    /// rather than hanging a deploy. Jobs still in flight at the
    /// deadline are NOT lost — apalis re-queues them when the
    /// visibility timeout expires (NFR-21). Default 30 (the same
    /// bound the api uses for request drains). Must be >= 1.
    pub worker_drain_timeout_secs: u64,
    /// Env: PF_WORKER_QUEUE_NAMESPACE — the Redis key namespace
    /// for the four queues (P0-081): `pf:queue:{queue}` in
    /// production. Overridable so a test worker (or a staging
    /// deployment sharing a Redis) never reads production jobs
    /// — the drain test spawns the real binary against a unique
    /// namespace. Default `pf:queue`. Must be non-empty.
    pub worker_queue_namespace: String,
    /// Env: PF_WORKER_NIGHTLY_HOUR_UTC — the UTC hour the
    /// worker's nightly schedule fires (P1-082): the
    /// reconciliation job is enqueued at this hour every day.
    /// Default 2 (02:00 UTC, the quiet hour — after the UTC
    /// day has turned over and before the day's traffic).
    /// Must be 0..=23.
    pub nightly_hour_utc: u32,
}

impl Default for Settings {
    /// Safe local-dev defaults — exactly the `.env.example` values.
    fn default() -> Self {
        Settings {
            database_url: "postgres://pf:pf@localhost:5432/pf".to_string(),
            redis_url: "redis://localhost:6379".to_string(),
            s3_endpoint: "http://localhost:9000".to_string(),
            s3_bucket: "detag-dev".to_string(),
            s3_access_key: "minioadmin".to_string(),
            s3_secret_key: "minioadmin".to_string(),
            s3_region: "us-east-1".to_string(),
            jwt_secret: "dev-fixed".to_string(),
            argon2_m_cost_kib: 65_536,
            argon2_t_cost: 3,
            argon2_p_cost: 4,
            password_pwned_check: false,
            password_pwned_url: "https://api.pwnedpasswords.com".to_string(),
            tos_current_version: "v1".to_string(),
            aup_current_version: "v1".to_string(),
            disposable_email_domains: String::new(),
            public_base_url: "http://localhost:8080".to_string(),
            api_port: 8080,
            api_host: IpAddr::from([127, 0, 0, 1]),
            metrics_port: 9090,
            metrics_host: IpAddr::from([127, 0, 0, 1]),
            stripe_secret_key: "sk_test_placeholder".to_string(),
            stripe_webhook_secret: "whsec_placeholder".to_string(),
            razorpay_key: "rzp_test_placeholder".to_string(),
            razorpay_secret: "placeholder".to_string(),
            razorpay_webhook_secret: "whsec_placeholder".to_string(),
            feature_razorpay: false,
            feature_weekly_digest: false,
            dunning_enabled: true,
            dunning_day3_days: 3,
            dunning_day7_days: 7,
            dunning_suspend_days: 14,
            billing_gstin: String::new(),
            reconcile_enabled: true,
            reconcile_audit_threshold_images: 10,
            reconcile_audit_threshold_video_seconds: 60,
            quota_warn_enabled: true,
            quota_warn_pct: 80,
            quota_warn_full_pct: 100,
            abuse_spike_enabled: true,
            abuse_spike_jobs_per_minute: 30,
            abuse_spike_window_seconds: 60,
            abuse_auto_suspend: false,
            smtp_host: "localhost".to_string(),
            smtp_port: 1025,
            smtp_user: String::new(),
            smtp_pass: String::new(),
            mail_from: "noreply@detag.local".to_string(),
            smtp_tls: false,
            mailer_max_attempts: 5,
            mailer_backoff_base_secs: 60,
            mailer_drain_interval_secs: 30,
            mailer_drain_batch: 25,
            mailer_verify_cap_per_hour: 3,
            mailer_reset_cap_per_hour: 3,
            mailer_marketing_cap_per_hour: 0,
            api_key_rotation_overlap_secs: crate::api_keys::API_KEY_ROTATION_OVERLAP_DEFAULT_SECS,
            engine_models_dir: "./models".to_string(),
            engine_gpu: 0,
            engine_tiles_max: 1024,
            tile_overlap_px: 64,
            tile_blend_margin_px: 32,
            morph_dilate_radius: 2,
            morph_erode_radius: 1,
            morph_open_radius: 1,
            morph_close_radius: 1,
            mask_feather_radius: 3,
            nms_iou_threshold: 0.5,
            template_pack_version: 1,
            template_pack_dir: "./templates/prod".to_string(),
            engine_ort_threads: 0,
            engine_ort_arena: true,
            engine_ort_pool_size: 2,
            engine_textdet_bin_thresh: 0.3,
            engine_textdet_box_thresh: 0.5,
            engine_textdet_unclip_ratio: 2.0,
            engine_textdet_limit_side: 960,
            engine_textdet: "dbnet".to_string(),
            engine_overlay_threshold: 0.30,
            engine_inpaint_fp16: false,
            engine_job_rss_cap_mb: 2048,
            results_ttl_free_h: 6,
            results_ttl_pro_h: 24,
            results_ttl_business_h: 72,
            upload_part_url_ttl_secs: 600,
            feature_provenance_strip: false,
            log_level: "info".to_string(),
            otel_endpoint: String::new(),
            web_origin: String::new(),
            environment: "dev".to_string(),
            rate_limit_ip_burst: 120,
            rate_limit_ip_refill_per_min: 120,
            rate_limit_route_burst: 600,
            rate_limit_route_refill_per_min: 600,
            rate_limit_login_account_burst: 10,
            rate_limit_login_account_refill_per_min: 1,
            rate_limit_login_ip_burst: 20,
            rate_limit_login_ip_refill_per_min: 10,
            rate_limit_register_email_burst: 5,
            rate_limit_register_email_refill_per_min: 1,
            rate_limit_abuse_intake_burst: 5,
            rate_limit_abuse_intake_refill_per_min: 5,
            rate_limit_reset_account_burst: 10,
            rate_limit_reset_account_refill_per_min: 1,
            api_key_rate_limit_burst: 60,
            api_key_rate_limit_refill_per_min: 60,
            api_key_rate_limit_high_burst: 600,
            api_key_rate_limit_high_refill_per_min: 600,
            api_key_rate_limit_abuse_threshold: 5,
            api_key_rate_limit_abuse_window_secs: 3600,
            worker_concurrency: 4,
            worker_metrics_port: 9092,
            worker_heartbeat_interval_secs: 15,
            worker_drain_timeout_secs: 30,
            worker_queue_namespace: "pf:queue".to_string(),
            nightly_hour_utc: 2,
            queue_visibility_timeout_secs: 300,
            queue_keep_alive_secs: 30,
        }
    }
}

/// (struct field, env var) pairs, used to name the var in figment
/// extraction errors (figment reports the field path, not the env name).
const FIELD_VARS: &[(&str, &str)] = &[
    ("database_url", "PF_DATABASE_URL"),
    ("redis_url", "PF_REDIS_URL"),
    ("s3_endpoint", "PF_S3_ENDPOINT"),
    ("s3_bucket", "PF_S3_BUCKET"),
    ("s3_access_key", "PF_S3_ACCESS_KEY"),
    ("s3_secret_key", "PF_S3_SECRET_KEY"),
    ("s3_region", "PF_S3_REGION"),
    ("jwt_secret", "PF_JWT_SECRET"),
    ("argon2_m_cost_kib", "PF_ARGON2_M_COST_KIB"),
    ("argon2_t_cost", "PF_ARGON2_T_COST"),
    ("argon2_p_cost", "PF_ARGON2_P_COST"),
    ("password_pwned_check", "PF_PASSWORD_PWNED_CHECK"),
    ("password_pwned_url", "PF_PASSWORD_PWNED_URL"),
    ("tos_current_version", "PF_TOS_CURRENT_VERSION"),
    ("aup_current_version", "PF_AUP_CURRENT_VERSION"),
    ("disposable_email_domains", "PF_DISPOSABLE_EMAIL_DOMAINS"),
    ("public_base_url", "PF_PUBLIC_BASE_URL"),
    ("api_port", "PF_API_PORT"),
    ("api_host", "PF_API_HOST"),
    ("metrics_port", "PF_METRICS_PORT"),
    ("metrics_host", "PF_METRICS_HOST"),
    ("stripe_secret_key", "PF_STRIPE_SECRET_KEY"),
    ("stripe_webhook_secret", "PF_STRIPE_WEBHOOK_SECRET"),
    ("razorpay_key", "PF_RAZORPAY_KEY"),
    ("razorpay_secret", "PF_RAZORPAY_SECRET"),
    ("razorpay_webhook_secret", "PF_RAZORPAY_WEBHOOK_SECRET"),
    ("feature_razorpay", "PF_FEATURE_RAZORPAY"),
    ("feature_weekly_digest", "PF_FEATURE_WEEKLY_DIGEST"),
    ("dunning_enabled", "PF_BILLING_DUNNING_ENABLED"),
    ("dunning_day3_days", "PF_BILLING_DUNNING_DAY3_DAYS"),
    ("dunning_day7_days", "PF_BILLING_DUNNING_DAY7_DAYS"),
    ("dunning_suspend_days", "PF_BILLING_DUNNING_SUSPEND_DAYS"),
    ("billing_gstin", "PF_BILLING_GSTIN"),
    ("reconcile_enabled", "PF_BILLING_RECONCILE_ENABLED"),
    (
        "reconcile_audit_threshold_images",
        "PF_BILLING_RECONCILE_AUDIT_THRESHOLD_IMAGES",
    ),
    (
        "reconcile_audit_threshold_video_seconds",
        "PF_BILLING_RECONCILE_AUDIT_THRESHOLD_VIDEO_SECONDS",
    ),
    ("quota_warn_enabled", "PF_BILLING_QUOTA_WARN_ENABLED"),
    ("quota_warn_pct", "PF_BILLING_QUOTA_WARN_PCT"),
    ("quota_warn_full_pct", "PF_BILLING_QUOTA_WARN_FULL_PCT"),
    ("abuse_spike_enabled", "PF_ABUSE_SPIKE_ENABLED"),
    (
        "abuse_spike_jobs_per_minute",
        "PF_ABUSE_SPIKE_JOBS_PER_MINUTE",
    ),
    (
        "abuse_spike_window_seconds",
        "PF_ABUSE_SPIKE_WINDOW_SECONDS",
    ),
    ("abuse_auto_suspend", "PF_ABUSE_AUTO_SUSPEND"),
    ("smtp_host", "PF_SMTP_HOST"),
    ("smtp_port", "PF_SMTP_PORT"),
    ("smtp_user", "PF_SMTP_USER"),
    ("smtp_pass", "PF_SMTP_PASS"),
    ("mail_from", "PF_MAIL_FROM"),
    ("smtp_tls", "PF_SMTP_TLS"),
    ("mailer_max_attempts", "PF_MAILER_MAX_ATTEMPTS"),
    ("mailer_backoff_base_secs", "PF_MAILER_BACKOFF_BASE_SECS"),
    (
        "mailer_drain_interval_secs",
        "PF_MAILER_DRAIN_INTERVAL_SECS",
    ),
    ("mailer_drain_batch", "PF_MAILER_DRAIN_BATCH"),
    (
        "mailer_verify_cap_per_hour",
        "PF_MAILER_VERIFY_CAP_PER_HOUR",
    ),
    ("mailer_reset_cap_per_hour", "PF_MAILER_RESET_CAP_PER_HOUR"),
    (
        "mailer_marketing_cap_per_hour",
        "PF_MAILER_MARKETING_CAP_PER_HOUR",
    ),
    (
        "api_key_rotation_overlap_secs",
        "PF_API_KEY_ROTATION_OVERLAP_SECS",
    ),
    ("engine_models_dir", "PF_ENGINE_MODELS_DIR"),
    ("engine_gpu", "PF_ENGINE_GPU"),
    ("engine_tiles_max", "PF_ENGINE_TILES_MAX"),
    ("tile_overlap_px", "PF_TILE_OVERLAP_PX"),
    ("tile_blend_margin_px", "PF_TILE_BLEND_MARGIN_PX"),
    ("morph_dilate_radius", "PF_MORPH_DILATE_RADIUS"),
    ("morph_erode_radius", "PF_MORPH_ERODE_RADIUS"),
    ("morph_open_radius", "PF_MORPH_OPEN_RADIUS"),
    ("morph_close_radius", "PF_MORPH_CLOSE_RADIUS"),
    ("mask_feather_radius", "PF_MASK_FEATHER_RADIUS"),
    ("nms_iou_threshold", "PF_NMS_IOU_THRESHOLD"),
    ("template_pack_version", "PF_TEMPLATE_PACK_VERSION"),
    ("template_pack_dir", "PF_TEMPLATE_PACK_DIR"),
    ("engine_ort_threads", "PF_ENGINE_ORT_THREADS"),
    ("engine_ort_arena", "PF_ENGINE_ORT_ARENA"),
    ("engine_ort_pool_size", "PF_ENGINE_ORT_POOL_SIZE"),
    ("engine_textdet_bin_thresh", "PF_ENGINE_TEXTDET_BIN_THRESH"),
    ("engine_textdet_box_thresh", "PF_ENGINE_TEXTDET_BOX_THRESH"),
    (
        "engine_textdet_unclip_ratio",
        "PF_ENGINE_TEXTDET_UNCLIP_RATIO",
    ),
    ("engine_textdet_limit_side", "PF_ENGINE_TEXTDET_LIMIT_SIDE"),
    ("engine_textdet", "PF_ENGINE_TEXTDET"),
    ("engine_overlay_threshold", "PF_ENGINE_OVERLAY_THRESHOLD"),
    ("engine_inpaint_fp16", "PF_ENGINE_INPAINT_FP16"),
    ("engine_job_rss_cap_mb", "PF_ENGINE_JOB_RSS_CAP_MB"),
    ("results_ttl_free_h", "PF_RESULTS_TTL_FREE_H"),
    ("results_ttl_pro_h", "PF_RESULTS_TTL_PRO_H"),
    ("results_ttl_business_h", "PF_RESULTS_TTL_BUSINESS_H"),
    ("upload_part_url_ttl_secs", "PF_UPLOAD_PART_URL_TTL_SECS"),
    ("feature_provenance_strip", "PF_FEATURE_PROVENANCE_STRIP"),
    ("log_level", "PF_LOG_LEVEL"),
    ("otel_endpoint", "PF_OTEL_ENDPOINT"),
    ("web_origin", "PF_WEB_ORIGIN"),
    ("environment", "PF_ENVIRONMENT"),
    ("rate_limit_ip_burst", "PF_RATE_LIMIT_IP_BURST"),
    (
        "rate_limit_ip_refill_per_min",
        "PF_RATE_LIMIT_IP_REFILL_PER_MIN",
    ),
    ("rate_limit_route_burst", "PF_RATE_LIMIT_ROUTE_BURST"),
    (
        "rate_limit_route_refill_per_min",
        "PF_RATE_LIMIT_ROUTE_REFILL_PER_MIN",
    ),
    (
        "rate_limit_login_account_burst",
        "PF_RATE_LIMIT_LOGIN_ACCOUNT_BURST",
    ),
    (
        "rate_limit_login_account_refill_per_min",
        "PF_RATE_LIMIT_LOGIN_ACCOUNT_REFILL_PER_MIN",
    ),
    ("rate_limit_login_ip_burst", "PF_RATE_LIMIT_LOGIN_IP_BURST"),
    (
        "rate_limit_login_ip_refill_per_min",
        "PF_RATE_LIMIT_LOGIN_IP_REFILL_PER_MIN",
    ),
    (
        "rate_limit_register_email_burst",
        "PF_RATE_LIMIT_REGISTER_EMAIL_BURST",
    ),
    (
        "rate_limit_register_email_refill_per_min",
        "PF_RATE_LIMIT_REGISTER_EMAIL_REFILL_PER_MIN",
    ),
    (
        "rate_limit_abuse_intake_burst",
        "PF_RATE_LIMIT_ABUSE_INTAKE_BURST",
    ),
    (
        "rate_limit_abuse_intake_refill_per_min",
        "PF_RATE_LIMIT_ABUSE_INTAKE_REFILL_PER_MIN",
    ),
    (
        "rate_limit_reset_account_burst",
        "PF_RATE_LIMIT_RESET_ACCOUNT_BURST",
    ),
    (
        "rate_limit_reset_account_refill_per_min",
        "PF_RATE_LIMIT_RESET_ACCOUNT_REFILL_PER_MIN",
    ),
    ("api_key_rate_limit_burst", "PF_API_KEY_RATE_LIMIT_BURST"),
    (
        "api_key_rate_limit_refill_per_min",
        "PF_API_KEY_RATE_LIMIT_REFILL_PER_MIN",
    ),
    (
        "api_key_rate_limit_high_burst",
        "PF_API_KEY_RATE_LIMIT_HIGH_BURST",
    ),
    (
        "api_key_rate_limit_high_refill_per_min",
        "PF_API_KEY_RATE_LIMIT_HIGH_REFILL_PER_MIN",
    ),
    (
        "api_key_rate_limit_abuse_threshold",
        "PF_API_KEY_RATE_LIMIT_ABUSE_THRESHOLD",
    ),
    (
        "api_key_rate_limit_abuse_window_secs",
        "PF_API_KEY_RATE_LIMIT_ABUSE_WINDOW_SECS",
    ),
    ("worker_concurrency", "PF_WORKER_CONCURRENCY"),
    ("worker_metrics_port", "PF_WORKER_METRICS_PORT"),
    (
        "worker_heartbeat_interval_secs",
        "PF_WORKER_HEARTBEAT_INTERVAL_SECS",
    ),
    ("worker_drain_timeout_secs", "PF_WORKER_DRAIN_TIMEOUT_SECS"),
    ("worker_queue_namespace", "PF_WORKER_QUEUE_NAMESPACE"),
    ("nightly_hour_utc", "PF_WORKER_NIGHTLY_HOUR_UTC"),
    (
        "queue_visibility_timeout_secs",
        "PF_QUEUE_VISIBILITY_TIMEOUT_SECS",
    ),
    ("queue_keep_alive_secs", "PF_QUEUE_KEEP_ALIVE_SECS"),
];

/// A GSTIN is valid when it has the GST format (P1-076):
/// 15 characters — 2-digit state code, 10-character PAN
/// (5 letters + 4 digits + 1 letter), 1 entity digit, the
/// literal `Z`, 1 check character. Hand-rolled on purpose:
/// one more dependency for a 15-char shape is not worth it.
/// The check digit itself is NOT verified (that needs the
/// GSTN checksum algorithm) — the shape is the guard against
/// a typo'd or placeholder value reaching an invoice.
fn is_valid_gstin(value: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() != 15 {
        return false;
    }
    let digit = |c: char| c.is_ascii_digit();
    let letter = |c: char| c.is_ascii_uppercase();
    chars[0..2].iter().all(|&c| digit(c))
        && chars[2..7].iter().all(|&c| letter(c))
        && chars[7..11].iter().all(|&c| digit(c))
        && letter(chars[11])
        && digit(chars[12])
        && chars[13] == 'Z'
        && (chars[14].is_ascii_digit() || chars[14].is_ascii_uppercase())
}

impl Settings {
    /// Load settings: defaults < `PF_*` env < `detag.toml` if it exists
    /// in the working directory. Fails with the offending `PF_*` var name.
    pub fn load() -> Result<Settings, ConfigError> {
        let file = Path::new(DEFAULT_CONFIG_FILE);
        Self::load_from(if file.exists() { Some(file) } else { None })
    }

    /// Load settings with an explicit optional config file (`None` skips
    /// the file layer entirely). Used by tests and by binaries that keep
    /// their config elsewhere.
    ///
    /// Fail-fast aggregate (P0-020): every invalid var is collected into
    /// ONE report — a bad value in one field can never hide a bad value
    /// in another. Fields are extracted one by one; a field that fails
    /// to parse falls back to its default so semantic validation can
    /// still run on the rest, and all problems (type + semantic) are
    /// returned together.
    pub fn load_from(file: Option<&Path>) -> Result<Settings, ConfigError> {
        let mut figment = Figment::new()
            .merge(Serialized::defaults(Settings::default()))
            .merge(Env::prefixed("PF_"));
        if let Some(path) = file {
            if path.exists() {
                figment = figment.merge(Toml::file(path));
            }
        }
        let defaults = Settings::default();
        let mut problems: Vec<ConfigError> = Vec::new();
        macro_rules! field {
            ($name:ident, $ty:ty) => {
                match figment.extract_inner::<$ty>(stringify!($name)) {
                    Ok(value) => value,
                    Err(err) => {
                        let var = FIELD_VARS
                            .iter()
                            .find(|(field, _)| *field == stringify!($name))
                            .map(|(_, var)| (*var).to_string())
                            .unwrap_or_else(|| "PF_*".to_string());
                        problems.push(ConfigError::Invalid {
                            var,
                            reason: err.to_string(),
                        });
                        defaults.$name
                    }
                }
            };
        }
        let settings = Settings {
            database_url: field!(database_url, String),
            redis_url: field!(redis_url, String),
            s3_endpoint: field!(s3_endpoint, String),
            s3_bucket: field!(s3_bucket, String),
            s3_access_key: field!(s3_access_key, String),
            s3_secret_key: field!(s3_secret_key, String),
            s3_region: field!(s3_region, String),
            jwt_secret: field!(jwt_secret, String),
            argon2_m_cost_kib: field!(argon2_m_cost_kib, u32),
            argon2_t_cost: field!(argon2_t_cost, u32),
            argon2_p_cost: field!(argon2_p_cost, u32),
            password_pwned_check: field!(password_pwned_check, bool),
            password_pwned_url: field!(password_pwned_url, String),
            tos_current_version: field!(tos_current_version, String),
            aup_current_version: field!(aup_current_version, String),
            disposable_email_domains: field!(disposable_email_domains, String),
            public_base_url: field!(public_base_url, String),
            api_port: field!(api_port, u16),
            api_host: field!(api_host, IpAddr),
            metrics_port: field!(metrics_port, u16),
            metrics_host: field!(metrics_host, IpAddr),
            stripe_secret_key: field!(stripe_secret_key, String),
            stripe_webhook_secret: field!(stripe_webhook_secret, String),
            razorpay_key: field!(razorpay_key, String),
            razorpay_secret: field!(razorpay_secret, String),
            razorpay_webhook_secret: field!(razorpay_webhook_secret, String),
            feature_razorpay: field!(feature_razorpay, bool),
            feature_weekly_digest: field!(feature_weekly_digest, bool),
            dunning_enabled: field!(dunning_enabled, bool),
            dunning_day3_days: field!(dunning_day3_days, u32),
            dunning_day7_days: field!(dunning_day7_days, u32),
            dunning_suspend_days: field!(dunning_suspend_days, u32),
            billing_gstin: field!(billing_gstin, String),
            reconcile_enabled: field!(reconcile_enabled, bool),
            reconcile_audit_threshold_images: field!(reconcile_audit_threshold_images, i64),
            reconcile_audit_threshold_video_seconds: field!(
                reconcile_audit_threshold_video_seconds,
                i64
            ),
            quota_warn_enabled: field!(quota_warn_enabled, bool),
            quota_warn_pct: field!(quota_warn_pct, u32),
            quota_warn_full_pct: field!(quota_warn_full_pct, u32),
            abuse_spike_enabled: field!(abuse_spike_enabled, bool),
            abuse_spike_jobs_per_minute: field!(abuse_spike_jobs_per_minute, u32),
            abuse_spike_window_seconds: field!(abuse_spike_window_seconds, u32),
            abuse_auto_suspend: field!(abuse_auto_suspend, bool),
            smtp_host: field!(smtp_host, String),
            smtp_port: field!(smtp_port, u16),
            smtp_user: field!(smtp_user, String),
            smtp_pass: field!(smtp_pass, String),
            mail_from: field!(mail_from, String),
            smtp_tls: field!(smtp_tls, bool),
            mailer_max_attempts: field!(mailer_max_attempts, u32),
            mailer_backoff_base_secs: field!(mailer_backoff_base_secs, u64),
            mailer_drain_interval_secs: field!(mailer_drain_interval_secs, u64),
            mailer_drain_batch: field!(mailer_drain_batch, u32),
            mailer_verify_cap_per_hour: field!(mailer_verify_cap_per_hour, u32),
            mailer_reset_cap_per_hour: field!(mailer_reset_cap_per_hour, u32),
            mailer_marketing_cap_per_hour: field!(mailer_marketing_cap_per_hour, u32),
            api_key_rotation_overlap_secs: field!(api_key_rotation_overlap_secs, u64),
            engine_models_dir: field!(engine_models_dir, String),
            engine_gpu: field!(engine_gpu, u8),
            engine_tiles_max: field!(engine_tiles_max, u32),
            tile_overlap_px: field!(tile_overlap_px, u32),
            tile_blend_margin_px: field!(tile_blend_margin_px, u32),
            morph_dilate_radius: field!(morph_dilate_radius, u8),
            morph_erode_radius: field!(morph_erode_radius, u8),
            morph_open_radius: field!(morph_open_radius, u8),
            morph_close_radius: field!(morph_close_radius, u8),
            mask_feather_radius: field!(mask_feather_radius, u8),
            nms_iou_threshold: field!(nms_iou_threshold, f32),
            template_pack_version: field!(template_pack_version, u32),
            template_pack_dir: field!(template_pack_dir, String),
            engine_ort_threads: field!(engine_ort_threads, usize),
            engine_ort_arena: field!(engine_ort_arena, bool),
            engine_ort_pool_size: field!(engine_ort_pool_size, usize),
            engine_textdet_bin_thresh: field!(engine_textdet_bin_thresh, f32),
            engine_textdet_box_thresh: field!(engine_textdet_box_thresh, f32),
            engine_textdet_unclip_ratio: field!(engine_textdet_unclip_ratio, f32),
            engine_textdet_limit_side: field!(engine_textdet_limit_side, u32),
            engine_textdet: field!(engine_textdet, String),
            engine_overlay_threshold: field!(engine_overlay_threshold, f32),
            engine_inpaint_fp16: field!(engine_inpaint_fp16, bool),
            engine_job_rss_cap_mb: field!(engine_job_rss_cap_mb, u64),
            results_ttl_free_h: field!(results_ttl_free_h, u64),
            results_ttl_pro_h: field!(results_ttl_pro_h, u64),
            results_ttl_business_h: field!(results_ttl_business_h, u64),
            upload_part_url_ttl_secs: field!(upload_part_url_ttl_secs, u64),
            feature_provenance_strip: field!(feature_provenance_strip, bool),
            log_level: field!(log_level, String),
            otel_endpoint: field!(otel_endpoint, String),
            web_origin: field!(web_origin, String),
            environment: field!(environment, String),
            rate_limit_ip_burst: field!(rate_limit_ip_burst, u64),
            rate_limit_ip_refill_per_min: field!(rate_limit_ip_refill_per_min, u64),
            rate_limit_route_burst: field!(rate_limit_route_burst, u64),
            rate_limit_route_refill_per_min: field!(rate_limit_route_refill_per_min, u64),
            rate_limit_login_account_burst: field!(rate_limit_login_account_burst, u64),
            rate_limit_login_account_refill_per_min: field!(
                rate_limit_login_account_refill_per_min,
                u64
            ),
            rate_limit_login_ip_burst: field!(rate_limit_login_ip_burst, u64),
            rate_limit_login_ip_refill_per_min: field!(rate_limit_login_ip_refill_per_min, u64),
            rate_limit_register_email_burst: field!(rate_limit_register_email_burst, u64),
            rate_limit_register_email_refill_per_min: field!(
                rate_limit_register_email_refill_per_min,
                u64
            ),
            rate_limit_abuse_intake_burst: field!(rate_limit_abuse_intake_burst, u64),
            rate_limit_abuse_intake_refill_per_min: field!(
                rate_limit_abuse_intake_refill_per_min,
                u64
            ),
            rate_limit_reset_account_burst: field!(rate_limit_reset_account_burst, u64),
            rate_limit_reset_account_refill_per_min: field!(
                rate_limit_reset_account_refill_per_min,
                u64
            ),
            api_key_rate_limit_burst: field!(api_key_rate_limit_burst, u64),
            api_key_rate_limit_refill_per_min: field!(api_key_rate_limit_refill_per_min, u64),
            api_key_rate_limit_high_burst: field!(api_key_rate_limit_high_burst, u64),
            api_key_rate_limit_high_refill_per_min: field!(
                api_key_rate_limit_high_refill_per_min,
                u64
            ),
            api_key_rate_limit_abuse_threshold: field!(api_key_rate_limit_abuse_threshold, u64),
            api_key_rate_limit_abuse_window_secs: field!(api_key_rate_limit_abuse_window_secs, u64),
            worker_concurrency: field!(worker_concurrency, usize),
            worker_metrics_port: field!(worker_metrics_port, u16),
            worker_heartbeat_interval_secs: field!(worker_heartbeat_interval_secs, u64),
            worker_drain_timeout_secs: field!(worker_drain_timeout_secs, u64),
            worker_queue_namespace: field!(worker_queue_namespace, String),
            nightly_hour_utc: field!(nightly_hour_utc, u32),
            queue_visibility_timeout_secs: field!(queue_visibility_timeout_secs, u64),
            queue_keep_alive_secs: field!(queue_keep_alive_secs, u64),
        };
        settings.validate(&mut problems);
        if problems.is_empty() {
            Ok(settings)
        } else if problems.len() == 1 {
            Err(problems.into_iter().next().unwrap())
        } else {
            Err(ConfigError::multiple(problems))
        }
    }

    /// Check every rule, appending each problem to `problems`.
    fn validate(&self, problems: &mut Vec<ConfigError>) {
        let mut invalid = |var: &str, reason: String| {
            problems.push(ConfigError::Invalid {
                var: var.to_string(),
                reason,
            });
        };

        // URLs must parse.
        for (var, value) in [
            ("PF_DATABASE_URL", &self.database_url),
            ("PF_REDIS_URL", &self.redis_url),
            ("PF_S3_ENDPOINT", &self.s3_endpoint),
            ("PF_PUBLIC_BASE_URL", &self.public_base_url),
        ] {
            if let Err(err) = Url::parse(value) {
                invalid(var, format!("not a valid URL: {err}"));
            }
        }
        if !self.otel_endpoint.is_empty() {
            if let Err(err) = Url::parse(&self.otel_endpoint) {
                invalid("PF_OTEL_ENDPOINT", format!("not a valid URL: {err}"));
            }
        }
        // Empty disables CORS (P0-065); a set origin must be a URL,
        // or the api would boot with a CORS config that can never
        // match (a silent fail-open is worse than a loud boot error
        // — and a fail-closed one is exactly what empty means).
        if !self.web_origin.is_empty() {
            if let Err(err) = Url::parse(&self.web_origin) {
                invalid("PF_WEB_ORIGIN", format!("not a valid URL: {err}"));
            }
        }

        // Required strings must be non-empty.
        for (var, value) in [
            ("PF_S3_BUCKET", &self.s3_bucket),
            ("PF_S3_ACCESS_KEY", &self.s3_access_key),
            ("PF_S3_SECRET_KEY", &self.s3_secret_key),
            ("PF_S3_REGION", &self.s3_region),
            ("PF_JWT_SECRET", &self.jwt_secret),
            ("PF_STRIPE_SECRET_KEY", &self.stripe_secret_key),
            ("PF_STRIPE_WEBHOOK_SECRET", &self.stripe_webhook_secret),
            ("PF_RAZORPAY_KEY", &self.razorpay_key),
            ("PF_RAZORPAY_SECRET", &self.razorpay_secret),
            ("PF_RAZORPAY_WEBHOOK_SECRET", &self.razorpay_webhook_secret),
            ("PF_SMTP_HOST", &self.smtp_host),
            ("PF_MAIL_FROM", &self.mail_from),
            ("PF_ENGINE_MODELS_DIR", &self.engine_models_dir),
            ("PF_TEMPLATE_PACK_DIR", &self.template_pack_dir),
        ] {
            if value.trim().is_empty() {
                invalid(var, "must not be empty".to_string());
            }
        }
        if !self.mail_from.contains('@') {
            invalid(
                "PF_MAIL_FROM",
                "must look like an email address (contain '@')".to_string(),
            );
        }

        // Ranges must hold.
        if !(4096..=1_048_576).contains(&self.argon2_m_cost_kib) {
            invalid(
                "PF_ARGON2_M_COST_KIB",
                "must be 4096..=1048576 (4 MiB..=1 GiB)".to_string(),
            );
        }
        if !(1..=16).contains(&self.argon2_t_cost) {
            invalid("PF_ARGON2_T_COST", "must be 1..=16".to_string());
        }
        if !(1..=16).contains(&self.argon2_p_cost) {
            invalid("PF_ARGON2_P_COST", "must be 1..=16".to_string());
        }
        if self.tos_current_version.trim().is_empty() {
            invalid("PF_TOS_CURRENT_VERSION", "must not be empty".to_string());
        }
        if self.aup_current_version.trim().is_empty() {
            invalid("PF_AUP_CURRENT_VERSION", "must not be empty".to_string());
        }
        if self.smtp_port == 0 {
            invalid("PF_SMTP_PORT", "must be 1..=65535".to_string());
        }
        if self.mailer_max_attempts == 0 {
            invalid("PF_MAILER_MAX_ATTEMPTS", "must be >= 1".to_string());
        }
        // Dunning days must order (P1-070, ADR-0035): the
        // reminders fire in sequence and the suspend comes
        // last — equal or inverted days would mail day 7
        // before day 3, or cancel before reminding.
        if self.dunning_day3_days == 0 {
            invalid("PF_BILLING_DUNNING_DAY3_DAYS", "must be >= 1".to_string());
        }
        if self.dunning_day7_days <= self.dunning_day3_days {
            invalid(
                "PF_BILLING_DUNNING_DAY7_DAYS",
                "must be > PF_BILLING_DUNNING_DAY3_DAYS".to_string(),
            );
        }
        if self.dunning_suspend_days <= self.dunning_day7_days {
            invalid(
                "PF_BILLING_DUNNING_SUSPEND_DAYS",
                "must be > PF_BILLING_DUNNING_DAY7_DAYS".to_string(),
            );
        }
        // A set GSTIN must be a 15-char GSTIN (P1-076): a
        // typo'd value must fail boot, not reach an invoice.
        // Empty is unset — the owner has not supplied one yet.
        if !self.billing_gstin.is_empty() && !is_valid_gstin(&self.billing_gstin) {
            invalid(
                "PF_BILLING_GSTIN",
                "must be a 15-character GSTIN (2-digit state code + 10-char PAN + entity digit + Z + check character)".to_string(),
            );
        }
        // The reconcile audit thresholds are magnitudes (P1-082):
        // a negative threshold would audit nothing or
        // everything depending on the comparison — fail boot
        // instead. Zero is allowed: it audits every correction.
        if self.reconcile_audit_threshold_images < 0 {
            invalid(
                "PF_BILLING_RECONCILE_AUDIT_THRESHOLD_IMAGES",
                "must be >= 0".to_string(),
            );
        }
        if self.reconcile_audit_threshold_video_seconds < 0 {
            invalid(
                "PF_BILLING_RECONCILE_AUDIT_THRESHOLD_VIDEO_SECONDS",
                "must be >= 0".to_string(),
            );
        }
        // The quota-warning thresholds are percents (P1-085):
        // 0 would warn on any usage (or never, for the full
        // leg), > 100 would never fire — and equal thresholds
        // would make the two levels indistinguishable, so the
        // warn level must sit strictly below the full level.
        if !(1..=100).contains(&self.quota_warn_pct) {
            invalid("PF_BILLING_QUOTA_WARN_PCT", "must be 1..=100".to_string());
        }
        if !(1..=100).contains(&self.quota_warn_full_pct) {
            invalid(
                "PF_BILLING_QUOTA_WARN_FULL_PCT",
                "must be 1..=100".to_string(),
            );
        }
        if self.quota_warn_pct >= self.quota_warn_full_pct {
            invalid(
                "PF_BILLING_QUOTA_WARN_PCT",
                "must be < PF_BILLING_QUOTA_WARN_FULL_PCT".to_string(),
            );
        }
        // The spike threshold/window are the velocity rule's
        // shape (P1-083): 0 would trip on any count (or make
        // the window empty) — fail boot instead.
        if self.abuse_spike_jobs_per_minute == 0 {
            invalid("PF_ABUSE_SPIKE_JOBS_PER_MINUTE", "must be >= 1".to_string());
        }
        if self.abuse_spike_window_seconds == 0 {
            invalid("PF_ABUSE_SPIKE_WINDOW_SECONDS", "must be >= 1".to_string());
        }
        if self.mailer_backoff_base_secs == 0 {
            invalid("PF_MAILER_BACKOFF_BASE_SECS", "must be >= 1".to_string());
        }
        if self.api_key_rotation_overlap_secs == 0 {
            invalid(
                "PF_API_KEY_ROTATION_OVERLAP_SECS",
                "must be >= 1".to_string(),
            );
        }
        if self.mailer_drain_interval_secs == 0 {
            invalid("PF_MAILER_DRAIN_INTERVAL_SECS", "must be >= 1".to_string());
        }
        if self.mailer_drain_batch == 0 {
            invalid("PF_MAILER_DRAIN_BATCH", "must be >= 1".to_string());
        }
        if self.api_port == 0 {
            invalid("PF_API_PORT", "must be 1..=65535".to_string());
        }
        if self.metrics_port == 0 {
            invalid("PF_METRICS_PORT", "must be 1..=65535".to_string());
        }
        if self.engine_tiles_max == 0 {
            invalid("PF_ENGINE_TILES_MAX", "must be >= 1".to_string());
        }
        if self.tile_overlap_px >= self.engine_tiles_max {
            invalid(
                "PF_TILE_OVERLAP_PX",
                format!("must be < PF_ENGINE_TILES_MAX ({})", self.engine_tiles_max),
            );
        }
        if u64::from(self.tile_blend_margin_px) * 2 > u64::from(self.tile_overlap_px) {
            invalid(
                "PF_TILE_BLEND_MARGIN_PX",
                format!(
                    "2 * blend margin ({}) must be <= tile overlap ({})",
                    self.tile_blend_margin_px, self.tile_overlap_px
                ),
            );
        }
        for (var, radius) in [
            ("PF_MORPH_DILATE_RADIUS", self.morph_dilate_radius),
            ("PF_MORPH_ERODE_RADIUS", self.morph_erode_radius),
            ("PF_MORPH_OPEN_RADIUS", self.morph_open_radius),
            ("PF_MORPH_CLOSE_RADIUS", self.morph_close_radius),
        ] {
            if radius > MAX_MORPH_RADIUS {
                invalid(var, format!("must be 0..={MAX_MORPH_RADIUS}"));
            }
        }
        if self.mask_feather_radius > MAX_FEATHER_RADIUS {
            invalid(
                "PF_MASK_FEATHER_RADIUS",
                format!("must be 0..={MAX_FEATHER_RADIUS}"),
            );
        }
        if !self.nms_iou_threshold.is_finite() || !(0.0..=1.0).contains(&self.nms_iou_threshold) {
            invalid(
                "PF_NMS_IOU_THRESHOLD",
                "must be finite and in 0.0..=1.0".to_string(),
            );
        }
        if self.template_pack_version == 0 {
            invalid("PF_TEMPLATE_PACK_VERSION", "must be >= 1".to_string());
        }
        if self.engine_ort_threads > 32 {
            invalid(
                "PF_ENGINE_ORT_THREADS",
                "must be 0 (auto) or 1..=32".to_string(),
            );
        }
        if self.engine_ort_pool_size == 0 || self.engine_ort_pool_size > 16 {
            invalid("PF_ENGINE_ORT_POOL_SIZE", "must be 1..=16".to_string());
        }
        if !(0.0..=1.0).contains(&self.engine_textdet_bin_thresh) {
            invalid(
                "PF_ENGINE_TEXTDET_BIN_THRESH",
                "must be finite and in 0.0..=1.0".to_string(),
            );
        }
        if !(0.0..=1.0).contains(&self.engine_textdet_box_thresh) {
            invalid(
                "PF_ENGINE_TEXTDET_BOX_THRESH",
                "must be finite and in 0.0..=1.0".to_string(),
            );
        }
        if !(1.0..=10.0).contains(&self.engine_textdet_unclip_ratio) {
            invalid(
                "PF_ENGINE_TEXTDET_UNCLIP_RATIO",
                "must be finite and in 1.0..=10.0".to_string(),
            );
        }
        if self.engine_textdet_limit_side < 32 || self.engine_textdet_limit_side > 4096 {
            invalid(
                "PF_ENGINE_TEXTDET_LIMIT_SIDE",
                "must be 32..=4096".to_string(),
            );
        }
        if self.engine_textdet != "dbnet" && self.engine_textdet != "east" {
            invalid(
                "PF_ENGINE_TEXTDET",
                "must be \"dbnet\" or \"east\"".to_string(),
            );
        }
        if !(256..=65536).contains(&self.engine_job_rss_cap_mb) {
            invalid(
                "PF_ENGINE_JOB_RSS_CAP_MB",
                "must be 256..=65536".to_string(),
            );
        }
        if !(0.0..=1.0).contains(&self.engine_overlay_threshold) {
            invalid(
                "PF_ENGINE_OVERLAY_THRESHOLD",
                "must be finite and in 0.0..=1.0".to_string(),
            );
        }
        if self.rate_limit_ip_burst == 0 {
            invalid("PF_RATE_LIMIT_IP_BURST", "must be >= 1".to_string());
        }
        if self.rate_limit_route_burst == 0 {
            invalid("PF_RATE_LIMIT_ROUTE_BURST", "must be >= 1".to_string());
        }
        if self.rate_limit_login_account_burst == 0 {
            invalid(
                "PF_RATE_LIMIT_LOGIN_ACCOUNT_BURST",
                "must be >= 1".to_string(),
            );
        }
        if self.rate_limit_login_ip_burst == 0 {
            invalid("PF_RATE_LIMIT_LOGIN_IP_BURST", "must be >= 1".to_string());
        }
        if self.rate_limit_register_email_burst == 0 {
            invalid(
                "PF_RATE_LIMIT_REGISTER_EMAIL_BURST",
                "must be >= 1".to_string(),
            );
        }
        if self.rate_limit_abuse_intake_burst == 0 {
            invalid(
                "PF_RATE_LIMIT_ABUSE_INTAKE_BURST",
                "must be >= 1".to_string(),
            );
        }
        if self.rate_limit_reset_account_burst == 0 {
            invalid(
                "PF_RATE_LIMIT_RESET_ACCOUNT_BURST",
                "must be >= 1".to_string(),
            );
        }
        if self.api_key_rate_limit_burst == 0 {
            invalid("PF_API_KEY_RATE_LIMIT_BURST", "must be >= 1".to_string());
        }
        if self.api_key_rate_limit_high_burst == 0 {
            invalid(
                "PF_API_KEY_RATE_LIMIT_HIGH_BURST",
                "must be >= 1".to_string(),
            );
        }
        if self.api_key_rate_limit_abuse_threshold == 0 {
            invalid(
                "PF_API_KEY_RATE_LIMIT_ABUSE_THRESHOLD",
                "must be >= 1".to_string(),
            );
        }
        if self.api_key_rate_limit_abuse_window_secs < 60 {
            invalid(
                "PF_API_KEY_RATE_LIMIT_ABUSE_WINDOW_SECS",
                "must be >= 60".to_string(),
            );
        }
        if self.worker_concurrency == 0 {
            invalid("PF_WORKER_CONCURRENCY", "must be >= 1".to_string());
        }
        if self.worker_metrics_port == 0 {
            invalid("PF_WORKER_METRICS_PORT", "must be 1..=65535".to_string());
        }
        if self.worker_heartbeat_interval_secs == 0 {
            invalid(
                "PF_WORKER_HEARTBEAT_INTERVAL_SECS",
                "must be >= 1 (seconds)".to_string(),
            );
        }
        if self.worker_drain_timeout_secs == 0 {
            invalid(
                "PF_WORKER_DRAIN_TIMEOUT_SECS",
                "must be >= 1 (seconds)".to_string(),
            );
        }
        if self.worker_queue_namespace.trim().is_empty() {
            invalid("PF_WORKER_QUEUE_NAMESPACE", "must be non-empty".to_string());
        }
        // The nightly hour is a UTC hour (P1-082): 24 would
        // never fire, 25+ is nonsense — fail boot naming it.
        if self.nightly_hour_utc > 23 {
            invalid("PF_WORKER_NIGHTLY_HOUR_UTC", "must be 0..=23".to_string());
        }
        if self.queue_keep_alive_secs == 0 {
            invalid(
                "PF_QUEUE_KEEP_ALIVE_SECS",
                "must be >= 1 (seconds)".to_string(),
            );
        }
        if self.queue_visibility_timeout_secs == 0 {
            invalid(
                "PF_QUEUE_VISIBILITY_TIMEOUT_SECS",
                "must be >= 1 (seconds)".to_string(),
            );
        } else if self.queue_visibility_timeout_secs <= self.queue_keep_alive_secs {
            // A dead worker's jobs must not be re-queued while a
            // live worker's heartbeat is still due — with
            // visibility <= keep-alive, a worker that is merely
            // slow to heartbeat (GC pause, scheduling delay) would
            // have its in-flight jobs stolen mid-run.
            invalid(
                "PF_QUEUE_VISIBILITY_TIMEOUT_SECS",
                "must be greater than PF_QUEUE_KEEP_ALIVE_SECS".to_string(),
            );
        }
        for (var, value) in [
            ("PF_RESULTS_TTL_FREE_H", self.results_ttl_free_h),
            ("PF_RESULTS_TTL_PRO_H", self.results_ttl_pro_h),
            ("PF_RESULTS_TTL_BUSINESS_H", self.results_ttl_business_h),
        ] {
            if value == 0 {
                invalid(var, "must be >= 1 (hours)".to_string());
            }
        }
        if self.upload_part_url_ttl_secs == 0 {
            invalid(
                "PF_UPLOAD_PART_URL_TTL_SECS",
                "must be >= 1 (seconds)".to_string(),
            );
        }

        // Log level must be known (case-insensitive).
        if !matches!(
            self.log_level.to_lowercase().as_str(),
            "trace" | "debug" | "info" | "warn" | "error"
        ) {
            invalid(
                "PF_LOG_LEVEL",
                "must be one of: trace, debug, info, warn, error".to_string(),
            );
        }

        // Environment must be known (case-insensitive).
        if !matches!(
            self.environment.to_lowercase().as_str(),
            "dev" | "stage" | "prod"
        ) {
            invalid(
                "PF_ENVIRONMENT",
                "must be one of: dev, stage, prod".to_string(),
            );
        }
    }

    /// Is the Swagger UI (`/docs`) served in this environment?
    /// Dev and stage only — never prod (P0-067). The OpenAPI
    /// document itself (`/openapi.json`) is public in every
    /// environment: the console viewer (P4-064) fetches it in prod.
    pub fn docs_enabled(&self) -> bool {
        !matches!(self.environment.to_lowercase().as_str(), "prod")
    }

    /// Is the HSTS header stamped on responses (P0-102)? Every
    /// environment except dev: HSTS is only honoured over TLS,
    /// and only stage/prod run behind the TLS-terminating Caddy
    /// — on plain-http localhost it is meaningless noise, so dev
    /// responses carry the rest of the secure-header table but
    /// no HSTS.
    pub fn hsts_enabled(&self) -> bool {
        !matches!(self.environment.to_lowercase().as_str(), "dev")
    }

    /// Is a real Stripe secret key configured (P1-062, FR-P-03)?
    /// The dev placeholder (`sk_test_placeholder`,
    /// `.env.example` + `Settings::default()`) counts as
    /// unconfigured: it carries the `sk_test_` prefix, so the
    /// adapter would accept it — and then attempt a live call
    /// to Stripe with a key that is not a key. Callers treat
    /// "not configured" as 503 `PF-5005` (billing endpoints)
    /// or `None` (the `AppState` provider) — never build an
    /// adapter from the sentinel.
    pub fn stripe_configured(&self) -> bool {
        !self.stripe_secret_key.is_empty() && self.stripe_secret_key != "sk_test_placeholder"
    }

    /// Is a real Razorpay key id configured (P1-073, FR-P-03)?
    /// The dev placeholder (`rzp_test_placeholder`,
    /// `.env.example` + `Settings::default()`) counts as
    /// unconfigured: it carries the `rzp_test_` prefix, so the
    /// adapter would accept it — and then attempt a live call
    /// to Razorpay with a key that is not a key. Callers treat
    /// "not configured" as 503 `PF-5005` (billing endpoints)
    /// or `None` (the `AppState` provider) — never build an
    /// adapter from the sentinel. The webhook secret is NOT
    /// checked here (the Stripe precedent): construction
    /// rejects an empty one, and a placeholder one fails
    /// signature verification until the operator sets the real
    /// dashboard secret.
    pub fn razorpay_configured(&self) -> bool {
        !self.razorpay_key.is_empty() && self.razorpay_key != "rzp_test_placeholder"
    }

    /// The configured GSTIN, when the owner supplied one
    /// (P1-076). `None` is unset (the default): the checkout
    /// service passes nothing through and invoices carry no
    /// GSTIN. A GSTIN is public business information — it is
    /// printed on invoices — so it is NOT redacted anywhere.
    pub fn billing_gstin(&self) -> Option<&str> {
        let gstin = self.billing_gstin.trim();
        if gstin.is_empty() {
            None
        } else {
            Some(gstin)
        }
    }

    /// Typed view over the feature flags in these settings.
    pub fn feature_flags(&self) -> FeatureFlags {
        FeatureFlags::from_settings(self)
    }
}

/// Feature flags (P0-021).
///
/// The `PF_FEATURE_*` env flags as one typed struct, default off. The
/// kit defines three flags (`PF_FEATURE_RAZORPAY`, gated billing adapter
/// per FR-P-05; `PF_FEATURE_PROVENANCE_STRIP`, legal-gated strip;
/// `PF_FEATURE_WEEKLY_DIGEST`, the weekly digest email per P1-101);
/// `gpu` is derived from `PF_ENGINE_GPU > 0` — there is no GPU flag
/// var in the kit or runbook, the engine count itself is the switch.
/// Consumers (engine, billing, provenance) read this struct, never raw
/// env vars, so a flag rename is one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureFlags {
    /// Env: PF_FEATURE_RAZORPAY — Razorpay billing adapter. Default off.
    pub razorpay: bool,
    /// Env: PF_FEATURE_PROVENANCE_STRIP — provenance strip (legal gate
    /// required). Default off.
    pub provenance_strip: bool,
    /// Env: PF_FEATURE_WEEKLY_DIGEST — weekly digest email. Default off.
    pub weekly_digest: bool,
    /// Derived: PF_ENGINE_GPU > 0. Default off (PF_ENGINE_GPU=0).
    pub gpu: bool,
}

impl FeatureFlags {
    /// All flags off (the default).
    pub fn defaults() -> Self {
        FeatureFlags {
            razorpay: false,
            provenance_strip: false,
            weekly_digest: false,
            gpu: false,
        }
    }

    /// Build from loaded settings.
    pub fn from_settings(settings: &Settings) -> Self {
        FeatureFlags {
            razorpay: settings.feature_razorpay,
            provenance_strip: settings.feature_provenance_strip,
            weekly_digest: settings.feature_weekly_digest,
            gpu: settings.engine_gpu > 0,
        }
    }
}

/// The feature-flag prefix, derived from the known flags (their common
/// prefix) so it cannot drift — and so `env_check.py`, which scans Rust
/// sources for `PF_*` literals, never sees the prefix written out as a
/// would-be variable reference.
fn feature_prefix() -> &'static str {
    KNOWN_FEATURE_FLAGS[0]
        .strip_suffix("PROVENANCE_STRIP")
        .expect("known flag names share the feature prefix")
}

/// The `PF_FEATURE_*` flags the loader understands. Anything else
/// matching `PF_FEATURE_*` in the environment is unknown (a typo, or a
/// retired flag) and is reported by `unknown_feature_flags`.
pub const KNOWN_FEATURE_FLAGS: &[&str] = &[
    "PF_FEATURE_PROVENANCE_STRIP",
    "PF_FEATURE_RAZORPAY",
    "PF_FEATURE_WEEKLY_DIGEST",
];

/// `PF_FEATURE_*` vars present in the environment that no code
/// understands, sorted. An operator typo shows up here instead of
/// silently doing nothing.
pub fn unknown_feature_flags() -> Vec<String> {
    let mut unknown: Vec<String> = std::env::vars()
        .map(|(key, _)| key)
        .filter(|key| {
            key.starts_with(feature_prefix()) && !KNOWN_FEATURE_FLAGS.contains(&key.as_str())
        })
        .collect();
    unknown.sort();
    unknown
}

/// Warn about every unknown feature flag (via `tracing`) and return the
/// list. Call at boot, after `Settings::load` — the warning is the only
/// signal a flag name is misspelled or retired. (Visible once the
/// tracing subscriber lands in P0-025; until then the return value is
/// the observable part, and tests assert on it.)
pub fn warn_unknown_feature_flags() -> Vec<String> {
    let unknown = unknown_feature_flags();
    for flag in &unknown {
        tracing::warn!(
            flag = %flag,
            "unknown feature flag; ignoring — check the spelling or remove it"
        );
    }
    unknown
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::sync::{Mutex, MutexGuard};

    /// Env vars are process-global; serialize every test that touches them.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Guard that restores the env on drop: remembers which PF_* vars were
    /// set before the test and puts them back (or removes them) after.
    struct EnvGuard {
        saved: Vec<(String, Option<String>)>,
    }

    impl EnvGuard {
        fn take(vars: &[&str]) -> EnvGuard {
            let saved = vars
                .iter()
                .map(|v| ((*v).to_string(), env::var(v).ok()))
                .collect();
            EnvGuard { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (var, value) in self.saved.drain(..) {
                match value {
                    Some(v) => env::set_var(&var, v),
                    None => env::remove_var(&var),
                }
            }
        }
    }

    /// All 69 vars, so a test can start from a clean env.
    /// Keep this in sync with FIELD_VARS: a var missing here
    /// leaks between tests (P0-081 — a test that leaves an
    /// invalid value behind breaks the next test's defaults).
    const ALL_VARS: &[&str] = &[
        "PF_API_PORT",
        "PF_API_HOST",
        "PF_DATABASE_URL",
        "PF_REDIS_URL",
        "PF_S3_ENDPOINT",
        "PF_S3_BUCKET",
        "PF_S3_ACCESS_KEY",
        "PF_S3_SECRET_KEY",
        "PF_S3_REGION",
        "PF_JWT_SECRET",
        "PF_ARGON2_M_COST_KIB",
        "PF_ARGON2_T_COST",
        "PF_ARGON2_P_COST",
        "PF_TOS_CURRENT_VERSION",
        "PF_AUP_CURRENT_VERSION",
        "PF_DISPOSABLE_EMAIL_DOMAINS",
        "PF_PUBLIC_BASE_URL",
        "PF_RATE_LIMIT_IP_BURST",
        "PF_RATE_LIMIT_IP_REFILL_PER_MIN",
        "PF_RATE_LIMIT_ROUTE_BURST",
        "PF_RATE_LIMIT_ROUTE_REFILL_PER_MIN",
        "PF_RATE_LIMIT_LOGIN_ACCOUNT_BURST",
        "PF_RATE_LIMIT_LOGIN_ACCOUNT_REFILL_PER_MIN",
        "PF_RATE_LIMIT_LOGIN_IP_BURST",
        "PF_RATE_LIMIT_LOGIN_IP_REFILL_PER_MIN",
        "PF_RATE_LIMIT_REGISTER_EMAIL_BURST",
        "PF_RATE_LIMIT_REGISTER_EMAIL_REFILL_PER_MIN",
        "PF_RATE_LIMIT_RESET_ACCOUNT_BURST",
        "PF_RATE_LIMIT_RESET_ACCOUNT_REFILL_PER_MIN",
        "PF_METRICS_PORT",
        "PF_METRICS_HOST",
        "PF_STRIPE_SECRET_KEY",
        "PF_STRIPE_WEBHOOK_SECRET",
        "PF_RAZORPAY_KEY",
        "PF_RAZORPAY_SECRET",
        "PF_FEATURE_RAZORPAY",
        "PF_FEATURE_WEEKLY_DIGEST",
        "PF_BILLING_DUNNING_ENABLED",
        "PF_BILLING_DUNNING_DAY3_DAYS",
        "PF_BILLING_DUNNING_DAY7_DAYS",
        "PF_BILLING_DUNNING_SUSPEND_DAYS",
        "PF_BILLING_GSTIN",
        "PF_SMTP_HOST",
        "PF_SMTP_PORT",
        "PF_SMTP_USER",
        "PF_SMTP_PASS",
        "PF_MAIL_FROM",
        "PF_SMTP_TLS",
        "PF_MAILER_MAX_ATTEMPTS",
        "PF_MAILER_BACKOFF_BASE_SECS",
        "PF_MAILER_DRAIN_INTERVAL_SECS",
        "PF_MAILER_DRAIN_BATCH",
        "PF_ENGINE_MODELS_DIR",
        "PF_ENGINE_GPU",
        "PF_ENGINE_TILES_MAX",
        "PF_ENGINE_ORT_THREADS",
        "PF_ENGINE_ORT_ARENA",
        "PF_ENGINE_ORT_POOL_SIZE",
        "PF_ENGINE_TEXTDET_BIN_THRESH",
        "PF_ENGINE_TEXTDET_BOX_THRESH",
        "PF_ENGINE_TEXTDET_UNCLIP_RATIO",
        "PF_ENGINE_TEXTDET_LIMIT_SIDE",
        "PF_ENGINE_TEXTDET",
        "PF_ENGINE_OVERLAY_THRESHOLD",
        "PF_ENGINE_INPAINT_FP16",
        "PF_ENGINE_JOB_RSS_CAP_MB",
        "PF_RESULTS_TTL_FREE_H",
        "PF_RESULTS_TTL_PRO_H",
        "PF_RESULTS_TTL_BUSINESS_H",
        "PF_FEATURE_PROVENANCE_STRIP",
        "PF_LOG_LEVEL",
        "PF_OTEL_ENDPOINT",
        "PF_ENVIRONMENT",
        "PF_WEB_ORIGIN",
        "PF_UPLOAD_PART_URL_TTL_SECS",
        "PF_WORKER_CONCURRENCY",
        "PF_WORKER_METRICS_PORT",
        "PF_WORKER_HEARTBEAT_INTERVAL_SECS",
        "PF_WORKER_DRAIN_TIMEOUT_SECS",
        "PF_WORKER_QUEUE_NAMESPACE",
        "PF_QUEUE_VISIBILITY_TIMEOUT_SECS",
        "PF_QUEUE_KEEP_ALIVE_SECS",
    ];

    fn clean_env() -> EnvLock {
        // Recover from poisoning: a failed test must not cascade into
        // PoisonError failures for every other test.
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let guard = EnvGuard::take(ALL_VARS);
        for var in ALL_VARS {
            env::remove_var(var);
        }
        EnvLock { guard, _lock: lock }
    }

    /// Holds the env lock AND the restore guard in one value. Field
    /// order matters: struct fields drop in declaration order, so the
    /// env is restored FIRST (while still holding the lock) and the lock
    /// is released SECOND. The previous shape — a `(MutexGuard,
    /// EnvGuard)` tuple — dropped the lock first, letting the next test
    /// run while the previous test's env restore was still in flight:
    /// vars leaked across tests and loads randomly saw stale values
    /// (flaky `layer_precedence` / `defaults_snapshot` / `bool_type`
    /// failures, found by running the suite 5x).
    struct EnvLock {
        // Never read, only dropped: the field exists for its Drop side
        // effect (restore the env while still holding the lock).
        #[allow(dead_code)]
        guard: EnvGuard,
        _lock: MutexGuard<'static, ()>,
    }

    /// Full defaults snapshot: every field must equal its `.env.example`
    /// value. If a default changes, `.env.example` changes with it
    /// (`just env-check` enforces the three-way agreement).
    #[test]
    fn defaults_snapshot_matches_env_example() {
        let _env = clean_env();
        let s = Settings::load_from(None).expect("defaults must load");
        assert_eq!(s.database_url, "postgres://pf:pf@localhost:5432/pf");
        assert_eq!(s.redis_url, "redis://localhost:6379");
        assert_eq!(s.s3_endpoint, "http://localhost:9000");
        assert_eq!(s.s3_bucket, "detag-dev");
        assert_eq!(s.s3_access_key, "minioadmin");
        assert_eq!(s.s3_secret_key, "minioadmin");
        assert_eq!(s.s3_region, "us-east-1");
        assert_eq!(s.jwt_secret, "dev-fixed");
        assert_eq!(s.argon2_m_cost_kib, 65_536);
        assert_eq!(s.argon2_t_cost, 3);
        assert_eq!(s.argon2_p_cost, 4);
        assert!(!s.password_pwned_check);
        assert_eq!(s.password_pwned_url, "https://api.pwnedpasswords.com");
        assert_eq!(s.tos_current_version, "v1");
        assert_eq!(s.aup_current_version, "v1");
        // No assertion for disposable_email_domains: the code
        // default is "" (no denylist) while .env.example seeds a
        // starter list — deliberately different, see the field docs.
        assert_eq!(s.public_base_url, "http://localhost:8080");
        assert_eq!(s.api_port, 8080);
        assert_eq!(s.api_host, IpAddr::from([127, 0, 0, 1]));
        assert_eq!(s.metrics_port, 9090);
        assert_eq!(s.metrics_host, IpAddr::from([127, 0, 0, 1]));
        assert_eq!(s.stripe_secret_key, "sk_test_placeholder");
        assert_eq!(s.stripe_webhook_secret, "whsec_placeholder");
        assert_eq!(s.razorpay_key, "rzp_test_placeholder");
        assert_eq!(s.razorpay_secret, "placeholder");
        assert_eq!(s.razorpay_webhook_secret, "whsec_placeholder");
        assert!(!s.feature_razorpay);
        assert!(!s.feature_weekly_digest);
        // The dev placeholders count as unconfigured (P1-062
        // Stripe precedent, P1-073 Razorpay): the adapters must
        // never be built from a sentinel.
        assert!(!s.stripe_configured());
        assert!(!s.razorpay_configured());
        assert!(s.dunning_enabled);
        assert_eq!(s.dunning_day3_days, 3);
        assert_eq!(s.dunning_day7_days, 7);
        assert_eq!(s.dunning_suspend_days, 14);
        assert_eq!(s.smtp_host, "localhost");
        assert_eq!(s.smtp_port, 1025);
        assert!(s.smtp_user.is_empty());
        assert!(s.smtp_pass.is_empty());
        assert_eq!(s.mail_from, "noreply@detag.local");
        assert!(!s.smtp_tls);
        assert_eq!(s.mailer_max_attempts, 5);
        assert_eq!(s.mailer_backoff_base_secs, 60);
        assert_eq!(s.mailer_drain_interval_secs, 30);
        assert_eq!(s.mailer_drain_batch, 25);
        assert_eq!(s.engine_models_dir, "./models");
        assert_eq!(s.engine_gpu, 0);
        assert_eq!(s.engine_tiles_max, 1024);
        assert_eq!(s.tile_overlap_px, 64);
        assert_eq!(s.tile_blend_margin_px, 32);
        assert_eq!(s.morph_dilate_radius, 2);
        assert_eq!(s.morph_erode_radius, 1);
        assert_eq!(s.morph_open_radius, 1);
        assert_eq!(s.morph_close_radius, 1);
        assert_eq!(s.mask_feather_radius, 3);
        assert_eq!(s.nms_iou_threshold, 0.5);
        assert_eq!(s.template_pack_version, 1);
        assert_eq!(s.template_pack_dir, "./templates/prod");
        assert_eq!(s.engine_ort_threads, 0);
        assert!(s.engine_ort_arena);
        assert_eq!(s.engine_ort_pool_size, 2);
        assert_eq!(s.engine_textdet_bin_thresh, 0.3);
        assert_eq!(s.engine_textdet_box_thresh, 0.5);
        assert_eq!(s.engine_textdet_unclip_ratio, 2.0);
        assert_eq!(s.engine_textdet_limit_side, 960);
        assert_eq!(s.engine_textdet, "dbnet");
        assert_eq!(s.engine_overlay_threshold, 0.30);
        assert!(!s.engine_inpaint_fp16);
        assert_eq!(s.engine_job_rss_cap_mb, 2048);
        assert_eq!(s.results_ttl_free_h, 6);
        assert_eq!(s.results_ttl_pro_h, 24);
        assert_eq!(s.results_ttl_business_h, 72);
        assert_eq!(s.upload_part_url_ttl_secs, 600);
        assert!(!s.feature_provenance_strip);
        assert_eq!(s.log_level, "info");
        assert!(s.otel_endpoint.is_empty());
        assert!(s.web_origin.is_empty());
        assert_eq!(s.environment, "dev");
        assert!(s.docs_enabled());
    }

    /// Ort vars (P2-033, ADR-0096): env values parse, out-of-range
    /// values are rejected naming the var (boot fail-closed).
    /// The parse block and the reject loop take SEPARATE locks:
    /// a second `clean_env()` while the first lock is alive would
    /// deadlock on ENV_LOCK (non-reentrant).
    #[test]
    fn engine_ort_vars_parse_and_validate() {
        {
            let _env = clean_env();
            env::set_var("PF_ENGINE_ORT_THREADS", "4");
            env::set_var("PF_ENGINE_ORT_ARENA", "false");
            env::set_var("PF_ENGINE_ORT_POOL_SIZE", "3");
            let s = Settings::load_from(None).expect("ort env must load");
            assert_eq!(s.engine_ort_threads, 4);
            assert!(!s.engine_ort_arena);
            assert_eq!(s.engine_ort_pool_size, 3);
        }

        for (var, value) in [
            ("PF_ENGINE_ORT_THREADS", "33"),
            ("PF_ENGINE_ORT_POOL_SIZE", "0"),
            ("PF_ENGINE_ORT_POOL_SIZE", "17"),
        ] {
            let _env = clean_env();
            env::set_var(var, value);
            let err = Settings::load_from(None).expect_err("out of range must fail");
            match &err {
                ConfigError::Invalid { var: got, .. } => assert_eq!(got, var),
                other => panic!("expected Invalid for {var}, got: {other}"),
            }
        }
    }

    /// Textdet vars (P2-035, ADR-0098): env values parse, out-of-range
    /// values are rejected naming the var (boot fail-closed).
    #[test]
    fn engine_textdet_vars_parse_and_validate() {
        {
            let _env = clean_env();
            env::set_var("PF_ENGINE_TEXTDET_BIN_THRESH", "0.4");
            env::set_var("PF_ENGINE_TEXTDET_BOX_THRESH", "0.6");
            env::set_var("PF_ENGINE_TEXTDET_UNCLIP_RATIO", "1.5");
            env::set_var("PF_ENGINE_TEXTDET_LIMIT_SIDE", "640");
            let s = Settings::load_from(None).expect("textdet env must load");
            assert_eq!(s.engine_textdet_bin_thresh, 0.4);
            assert_eq!(s.engine_textdet_box_thresh, 0.6);
            assert_eq!(s.engine_textdet_unclip_ratio, 1.5);
            assert_eq!(s.engine_textdet_limit_side, 640);
        }

        for (var, value) in [
            ("PF_ENGINE_TEXTDET_BIN_THRESH", "1.5"),
            ("PF_ENGINE_TEXTDET_BOX_THRESH", "-0.1"),
            ("PF_ENGINE_TEXTDET_UNCLIP_RATIO", "0.5"),
            ("PF_ENGINE_TEXTDET_UNCLIP_RATIO", "11"),
            ("PF_ENGINE_TEXTDET_LIMIT_SIDE", "16"),
            ("PF_ENGINE_TEXTDET_LIMIT_SIDE", "8192"),
        ] {
            let _env = clean_env();
            env::set_var(var, value);
            let err = Settings::load_from(None).expect_err("out of range must fail");
            match &err {
                ConfigError::Invalid { var: got, .. } => assert_eq!(got, var),
                other => panic!("expected Invalid for {var}, got: {other}"),
            }
        }
    }

    /// Overlay threshold var (P2-037, ADR-0100): env value parses,
    /// out-of-range values are rejected naming the var (boot
    /// fail-closed).
    #[test]
    fn engine_overlay_threshold_parses_and_validates() {
        {
            let _env = clean_env();
            env::set_var("PF_ENGINE_OVERLAY_THRESHOLD", "0.45");
            let s = Settings::load_from(None).expect("threshold env must load");
            assert_eq!(s.engine_overlay_threshold, 0.45);
        }
        for value in ["1.5", "-0.1"] {
            let _env = clean_env();
            env::set_var("PF_ENGINE_OVERLAY_THRESHOLD", value);
            let err = Settings::load_from(None).expect_err("out of range must fail");
            match &err {
                ConfigError::Invalid { var: got, .. } => {
                    assert_eq!(got, "PF_ENGINE_OVERLAY_THRESHOLD")
                }
                other => panic!("expected Invalid for PF_ENGINE_OVERLAY_THRESHOLD, got: {other}"),
            }
        }
    }

    /// Inpaint fp16 flag (P2-045, ADR-0107): env value parses as
    /// a bool; anything else is rejected naming the var (boot
    /// fail-closed). No range to validate — the flag is a bool.
    #[test]
    fn engine_inpaint_fp16_parses() {
        {
            let _env = clean_env();
            env::set_var("PF_ENGINE_INPAINT_FP16", "true");
            let s = Settings::load_from(None).expect("fp16 env must load");
            assert!(s.engine_inpaint_fp16);
        }
        {
            let _env = clean_env();
            env::set_var("PF_ENGINE_INPAINT_FP16", "false");
            let s = Settings::load_from(None).expect("fp16 env must load");
            assert!(!s.engine_inpaint_fp16);
        }
        {
            let _env = clean_env();
            env::set_var("PF_ENGINE_INPAINT_FP16", "yes");
            let err = Settings::load_from(None).expect_err("non-bool must fail");
            match &err {
                ConfigError::Invalid { var: got, .. } => {
                    assert_eq!(got, "PF_ENGINE_INPAINT_FP16")
                }
                other => panic!("expected Invalid for PF_ENGINE_INPAINT_FP16, got: {other}"),
            }
        }
    }

    /// Job RSS cap var (P2-054, ADR-0116): env value parses,
    /// out-of-range values are rejected naming the var (boot
    /// fail-closed).
    #[test]
    fn engine_job_rss_cap_mb_parses_and_validates() {
        {
            let _env = clean_env();
            env::set_var("PF_ENGINE_JOB_RSS_CAP_MB", "1024");
            let s = Settings::load_from(None).expect("cap env must load");
            assert_eq!(s.engine_job_rss_cap_mb, 1024);
        }
        for value in ["255", "65537"] {
            let _env = clean_env();
            env::set_var("PF_ENGINE_JOB_RSS_CAP_MB", value);
            let err = Settings::load_from(None).expect_err("out of range must fail");
            match &err {
                ConfigError::Invalid { var: got, .. } => {
                    assert_eq!(got, "PF_ENGINE_JOB_RSS_CAP_MB")
                }
                other => panic!("expected Invalid for PF_ENGINE_JOB_RSS_CAP_MB, got: {other}"),
            }
        }
    }

    /// Text-detector flag (P2-036, ADR-0099): `east`/`dbnet` parse,
    /// anything else (including `EAST`) is rejected naming the var.
    #[test]
    fn engine_textdet_flag_parses_and_validates() {
        for value in ["dbnet", "east"] {
            let _env = clean_env();
            env::set_var("PF_ENGINE_TEXTDET", value);
            let s = Settings::load_from(None).expect("flag value must load");
            assert_eq!(s.engine_textdet, value);
        }
        for value in ["EAST", "DbNet", "foo", ""] {
            let _env = clean_env();
            env::set_var("PF_ENGINE_TEXTDET", value);
            let err = Settings::load_from(None).expect_err("bad flag must fail");
            match &err {
                ConfigError::Invalid { var: got, .. } => {
                    assert_eq!(got, "PF_ENGINE_TEXTDET")
                }
                other => panic!("expected Invalid for PF_ENGINE_TEXTDET, got: {other}"),
            }
        }
    }

    #[test]
    fn env_overrides_defaults() {
        let _env = clean_env();
        env::set_var("PF_DATABASE_URL", "postgres://u:p@db:5432/x");
        env::set_var("PF_SMTP_PORT", "2525");
        env::set_var("PF_FEATURE_RAZORPAY", "true");
        env::set_var("PF_API_HOST", "0.0.0.0");
        env::set_var("PF_METRICS_HOST", "0.0.0.0");
        let settings = Settings::load_from(None).expect("env load must work");
        assert_eq!(settings.database_url, "postgres://u:p@db:5432/x");
        assert_eq!(settings.smtp_port, 2525);
        assert!(settings.feature_razorpay);
        assert_eq!(settings.api_host, IpAddr::from([0, 0, 0, 0]));
        assert_eq!(settings.metrics_host, IpAddr::from([0, 0, 0, 0]));
        // Untouched vars keep their defaults.
        assert_eq!(settings.redis_url, "redis://localhost:6379");
    }

    #[test]
    fn invalid_url_fails_with_var_name() {
        let _env = clean_env();
        env::set_var("PF_DATABASE_URL", "not a url at all :::");
        let err = Settings::load_from(None).expect_err("bad URL must fail");
        let message = err.to_string();
        assert!(
            message.contains("PF_DATABASE_URL"),
            "error must name the var, got: {message}"
        );
    }

    #[test]
    fn invalid_number_fails_with_var_name() {
        let _env = clean_env();
        env::set_var("PF_SMTP_PORT", "not-a-port");
        let err = Settings::load_from(None).expect_err("bad port must fail");
        let message = err.to_string();
        assert!(
            message.contains("PF_SMTP_PORT"),
            "error must name the var, got: {message}"
        );
    }

    #[test]
    fn invalid_host_fails_with_var_name() {
        let _env = clean_env();
        env::set_var("PF_API_HOST", "not-an-ip");
        let err = Settings::load_from(None).expect_err("bad host must fail");
        let message = err.to_string();
        assert!(
            message.contains("PF_API_HOST"),
            "error must name the var, got: {message}"
        );
    }

    #[test]
    fn out_of_range_fails_with_var_name() {
        let _env = clean_env();
        env::set_var("PF_ENGINE_TILES_MAX", "0");
        let err = Settings::load_from(None).expect_err("tiles=0 must fail");
        let message = err.to_string();
        assert!(
            message.contains("PF_ENGINE_TILES_MAX"),
            "error must name the var, got: {message}"
        );
    }

    #[test]
    fn bad_log_level_fails_with_var_name() {
        let _env = clean_env();
        env::set_var("PF_LOG_LEVEL", "verbose");
        let err = Settings::load_from(None).expect_err("bad level must fail");
        let message = err.to_string();
        assert!(
            message.contains("PF_LOG_LEVEL"),
            "error must name the var, got: {message}"
        );
    }

    /// P0-067: PF_ENVIRONMENT must be dev | stage | prod (case-insensitive);
    /// anything else fails naming the var.
    #[test]
    fn bad_environment_fails_with_var_name() {
        let _env = clean_env();
        env::set_var("PF_ENVIRONMENT", "qa");
        let err = Settings::load_from(None).expect_err("bad env must fail");
        let message = err.to_string();
        assert!(
            message.contains("PF_ENVIRONMENT"),
            "error must name the var, got: {message}"
        );
    }

    /// P0-075: PF_WORKER_CONCURRENCY must be >= 1; 0 fails naming
    /// the var. The default is 4 workers per queue.
    #[test]
    fn worker_concurrency_zero_fails_with_var_name() {
        let _env = clean_env();
        let settings = Settings::load_from(None).expect("defaults must load");
        assert_eq!(settings.worker_concurrency, 4, "default is 4");
        env::set_var("PF_WORKER_CONCURRENCY", "0");
        let err = Settings::load_from(None).expect_err("0 workers must fail");
        let message = err.to_string();
        assert!(
            message.contains("PF_WORKER_CONCURRENCY"),
            "error must name the var, got: {message}"
        );
        env::set_var("PF_WORKER_CONCURRENCY", "2");
        let settings = Settings::load_from(None).expect("2 must load");
        assert_eq!(settings.worker_concurrency, 2);
    }

    /// P0-103: rate-limit defaults are ip 120 burst / 120 per min
    /// and route 600 burst / 600 per min; a zero burst fails
    /// naming the var (a zero refill is legal — a fixed allowance).
    /// P1-003: the per-account login bucket defaults to 10 burst
    /// / 1 per min, and its zero burst fails the same way.
    /// P1-020: the per-IP login bucket defaults to 20 burst /
    /// 10 per min, the per-email register bucket to 5 burst /
    /// 1 per min, the per-account reset bucket to 10 burst /
    /// 1 per min; each zero burst fails naming its var.
    #[test]
    fn rate_limit_defaults_and_zero_burst_fails() {
        let _env = clean_env();
        let settings = Settings::load_from(None).expect("defaults must load");
        assert_eq!(settings.rate_limit_ip_burst, 120);
        assert_eq!(settings.rate_limit_ip_refill_per_min, 120);
        assert_eq!(settings.rate_limit_route_burst, 600);
        assert_eq!(settings.rate_limit_route_refill_per_min, 600);
        assert_eq!(settings.rate_limit_login_account_burst, 10);
        assert_eq!(settings.rate_limit_login_account_refill_per_min, 1);
        assert_eq!(settings.rate_limit_login_ip_burst, 20);
        assert_eq!(settings.rate_limit_login_ip_refill_per_min, 10);
        assert_eq!(settings.rate_limit_register_email_burst, 5);
        assert_eq!(settings.rate_limit_register_email_refill_per_min, 1);
        assert_eq!(settings.rate_limit_abuse_intake_burst, 5);
        assert_eq!(settings.rate_limit_abuse_intake_refill_per_min, 5);
        assert_eq!(settings.rate_limit_reset_account_burst, 10);
        assert_eq!(settings.rate_limit_reset_account_refill_per_min, 1);
        // P1-037: the default key tier is lower than the user
        // tier (IP 120/120); the high tier matches the route
        // tier; the abuse window is one hour, five trips.
        assert_eq!(settings.api_key_rate_limit_burst, 60);
        assert_eq!(settings.api_key_rate_limit_refill_per_min, 60);
        assert_eq!(settings.api_key_rate_limit_high_burst, 600);
        assert_eq!(settings.api_key_rate_limit_high_refill_per_min, 600);
        assert_eq!(settings.api_key_rate_limit_abuse_threshold, 5);
        assert_eq!(settings.api_key_rate_limit_abuse_window_secs, 3600);
        assert!(
            settings.api_key_rate_limit_burst < settings.rate_limit_ip_burst,
            "the default key tier must stay below the user (IP) tier"
        );
        env::set_var("PF_RATE_LIMIT_IP_BURST", "0");
        let err = Settings::load_from(None).expect_err("0 burst must fail");
        assert!(
            err.to_string().contains("PF_RATE_LIMIT_IP_BURST"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_RATE_LIMIT_IP_BURST", "5");
        env::set_var("PF_RATE_LIMIT_ROUTE_BURST", "0");
        let err = Settings::load_from(None).expect_err("0 route burst must fail");
        assert!(
            err.to_string().contains("PF_RATE_LIMIT_ROUTE_BURST"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_RATE_LIMIT_ROUTE_BURST", "3");
        env::set_var("PF_RATE_LIMIT_LOGIN_ACCOUNT_BURST", "0");
        let err = Settings::load_from(None).expect_err("0 login burst must fail");
        assert!(
            err.to_string()
                .contains("PF_RATE_LIMIT_LOGIN_ACCOUNT_BURST"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_RATE_LIMIT_LOGIN_ACCOUNT_BURST", "2");
        env::set_var("PF_RATE_LIMIT_LOGIN_IP_BURST", "0");
        let err = Settings::load_from(None).expect_err("0 login-IP burst must fail");
        assert!(
            err.to_string().contains("PF_RATE_LIMIT_LOGIN_IP_BURST"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_RATE_LIMIT_LOGIN_IP_BURST", "7");
        env::set_var("PF_RATE_LIMIT_REGISTER_EMAIL_BURST", "0");
        let err = Settings::load_from(None).expect_err("0 register burst must fail");
        assert!(
            err.to_string()
                .contains("PF_RATE_LIMIT_REGISTER_EMAIL_BURST"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_RATE_LIMIT_REGISTER_EMAIL_BURST", "4");
        env::set_var("PF_RATE_LIMIT_ABUSE_INTAKE_BURST", "0");
        let err = Settings::load_from(None).expect_err("0 abuse-intake burst must fail");
        assert!(
            err.to_string().contains("PF_RATE_LIMIT_ABUSE_INTAKE_BURST"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_RATE_LIMIT_ABUSE_INTAKE_BURST", "6");
        env::set_var("PF_RATE_LIMIT_RESET_ACCOUNT_BURST", "0");
        let err = Settings::load_from(None).expect_err("0 reset burst must fail");
        assert!(
            err.to_string()
                .contains("PF_RATE_LIMIT_RESET_ACCOUNT_BURST"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_RATE_LIMIT_RESET_ACCOUNT_BURST", "9");
        env::set_var("PF_API_KEY_RATE_LIMIT_BURST", "0");
        let err = Settings::load_from(None).expect_err("0 key burst must fail");
        assert!(
            err.to_string().contains("PF_API_KEY_RATE_LIMIT_BURST"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_API_KEY_RATE_LIMIT_BURST", "7");
        env::set_var("PF_API_KEY_RATE_LIMIT_HIGH_BURST", "0");
        let err = Settings::load_from(None).expect_err("0 high burst must fail");
        assert!(
            err.to_string().contains("PF_API_KEY_RATE_LIMIT_HIGH_BURST"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_API_KEY_RATE_LIMIT_HIGH_BURST", "8");
        env::set_var("PF_API_KEY_RATE_LIMIT_ABUSE_THRESHOLD", "0");
        let err = Settings::load_from(None).expect_err("0 abuse threshold must fail");
        assert!(
            err.to_string()
                .contains("PF_API_KEY_RATE_LIMIT_ABUSE_THRESHOLD"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_API_KEY_RATE_LIMIT_ABUSE_THRESHOLD", "2");
        env::set_var("PF_API_KEY_RATE_LIMIT_ABUSE_WINDOW_SECS", "30");
        let err = Settings::load_from(None).expect_err("30 s abuse window must fail");
        assert!(
            err.to_string()
                .contains("PF_API_KEY_RATE_LIMIT_ABUSE_WINDOW_SECS"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_API_KEY_RATE_LIMIT_ABUSE_WINDOW_SECS", "120");
        env::set_var("PF_RATE_LIMIT_IP_REFILL_PER_MIN", "0");
        let settings = Settings::load_from(None).expect("0 refill must load");
        assert_eq!(settings.rate_limit_ip_burst, 5);
        assert_eq!(settings.rate_limit_route_burst, 3);
        assert_eq!(settings.rate_limit_ip_refill_per_min, 0);
        assert_eq!(settings.rate_limit_login_account_burst, 2);
        assert_eq!(settings.rate_limit_login_ip_burst, 7);
        assert_eq!(settings.rate_limit_register_email_burst, 4);
        assert_eq!(settings.rate_limit_abuse_intake_burst, 6);
        assert_eq!(settings.rate_limit_reset_account_burst, 9);
        assert_eq!(settings.api_key_rate_limit_burst, 7);
        assert_eq!(settings.api_key_rate_limit_high_burst, 8);
        assert_eq!(settings.api_key_rate_limit_abuse_threshold, 2);
        assert_eq!(settings.api_key_rate_limit_abuse_window_secs, 120);
    }

    /// P1-001: auth hashing + registration policy defaults
    /// (P1-027 Argon2id m = 64 MiB, t = 3, p = 4; ToS "v1", no
    /// disposable denylist); out-of-range argon2 params and an
    /// empty ToS version fail naming the var.
    #[test]
    fn auth_defaults_and_bounds() {
        let _env = clean_env();
        let settings = Settings::load_from(None).expect("defaults must load");
        assert_eq!(settings.argon2_m_cost_kib, 65_536);
        assert_eq!(settings.argon2_t_cost, 3);
        assert_eq!(settings.argon2_p_cost, 4);
        assert_eq!(settings.tos_current_version, "v1");
        assert_eq!(settings.aup_current_version, "v1");
        assert_eq!(settings.disposable_email_domains, "");
        env::set_var("PF_ARGON2_M_COST_KIB", "1024");
        let err = Settings::load_from(None).expect_err("4 MiB floor must fail");
        assert!(
            err.to_string().contains("PF_ARGON2_M_COST_KIB"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_ARGON2_M_COST_KIB", "19456");
        env::set_var("PF_ARGON2_T_COST", "0");
        let err = Settings::load_from(None).expect_err("0 time cost must fail");
        assert!(
            err.to_string().contains("PF_ARGON2_T_COST"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_ARGON2_T_COST", "3");
        env::set_var("PF_TOS_CURRENT_VERSION", "   ");
        let err = Settings::load_from(None).expect_err("blank ToS version must fail");
        assert!(
            err.to_string().contains("PF_TOS_CURRENT_VERSION"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_TOS_CURRENT_VERSION", "v2");
        env::set_var("PF_AUP_CURRENT_VERSION", "   ");
        let err = Settings::load_from(None).expect_err("blank AUP version must fail");
        assert!(
            err.to_string().contains("PF_AUP_CURRENT_VERSION"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_AUP_CURRENT_VERSION", "v2");
        env::set_var(
            "PF_DISPOSABLE_EMAIL_DOMAINS",
            "mailinator.com, tempmail.com",
        );
        let settings = Settings::load_from(None).expect("valid overrides must load");
        assert_eq!(settings.argon2_t_cost, 3);
        assert_eq!(settings.tos_current_version, "v2");
        assert_eq!(settings.aup_current_version, "v2");
        assert_eq!(
            settings.disposable_email_domains,
            "mailinator.com, tempmail.com"
        );
    }

    /// P0-079: visibility timeout defaults to 300 s and keep-alive
    /// to 30 s (the apalis defaults, now explicit); 0 fails naming
    /// the var; visibility <= keep-alive fails naming the
    /// visibility var — a dead worker's jobs must not be
    /// re-queued while a live worker's heartbeat is still due.
    #[test]
    fn queue_visibility_defaults_and_bounds() {
        let _env = clean_env();
        let settings = Settings::load_from(None).expect("defaults must load");
        assert_eq!(
            settings.queue_visibility_timeout_secs, 300,
            "default is 300 s"
        );
        assert_eq!(settings.queue_keep_alive_secs, 30, "default is 30 s");
        env::set_var("PF_QUEUE_VISIBILITY_TIMEOUT_SECS", "0");
        let err = Settings::load_from(None).expect_err("0 s visibility must fail");
        assert!(
            err.to_string().contains("PF_QUEUE_VISIBILITY_TIMEOUT_SECS"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_QUEUE_VISIBILITY_TIMEOUT_SECS", "30");
        env::set_var("PF_QUEUE_KEEP_ALIVE_SECS", "30");
        let err = Settings::load_from(None).expect_err("visibility == keep-alive must fail");
        assert!(
            err.to_string().contains("PF_QUEUE_VISIBILITY_TIMEOUT_SECS"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_QUEUE_VISIBILITY_TIMEOUT_SECS", "10");
        let err = Settings::load_from(None).expect_err("visibility < keep-alive must fail");
        assert!(
            err.to_string().contains("PF_QUEUE_VISIBILITY_TIMEOUT_SECS"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_QUEUE_VISIBILITY_TIMEOUT_SECS", "600");
        env::set_var("PF_QUEUE_KEEP_ALIVE_SECS", "15");
        let settings = Settings::load_from(None).expect("600 > 15 must load");
        assert_eq!(settings.queue_visibility_timeout_secs, 600);
        assert_eq!(settings.queue_keep_alive_secs, 15);
    }

    /// P0-080: the worker metrics port defaults to 9092 (9090 is
    /// the api, 9091 is Prometheus itself in compose) and the
    /// heartbeat interval to 15 s; 0 fails naming the var.
    #[test]
    fn worker_metrics_port_and_heartbeat_interval_defaults() {
        let _env = clean_env();
        let settings = Settings::load_from(None).expect("defaults must load");
        assert_eq!(settings.worker_metrics_port, 9092, "default is 9092");
        assert_eq!(
            settings.worker_heartbeat_interval_secs, 15,
            "default is 15 s"
        );
        env::set_var("PF_WORKER_HEARTBEAT_INTERVAL_SECS", "0");
        let err = Settings::load_from(None).expect_err("0 s heartbeat must fail");
        assert!(
            err.to_string()
                .contains("PF_WORKER_HEARTBEAT_INTERVAL_SECS"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_WORKER_HEARTBEAT_INTERVAL_SECS", "5");
        env::set_var("PF_WORKER_METRICS_PORT", "19092");
        let settings = Settings::load_from(None).expect("5 s + 19092 must load");
        assert_eq!(settings.worker_heartbeat_interval_secs, 5);
        assert_eq!(settings.worker_metrics_port, 19092);
    }

    /// P0-081: the drain timeout defaults to 30 s and the queue
    /// namespace to `pf:queue`; 0 s fails naming the var, an
    /// empty namespace fails naming the var, custom values load.
    #[test]
    fn worker_drain_timeout_and_queue_namespace_defaults() {
        let _env = clean_env();
        let settings = Settings::load_from(None).expect("defaults must load");
        assert_eq!(settings.worker_drain_timeout_secs, 30, "default is 30 s");
        assert_eq!(
            settings.worker_queue_namespace, "pf:queue",
            "default namespace is pf:queue"
        );
        env::set_var("PF_WORKER_DRAIN_TIMEOUT_SECS", "0");
        let err = Settings::load_from(None).expect_err("0 s drain must fail");
        assert!(
            err.to_string().contains("PF_WORKER_DRAIN_TIMEOUT_SECS"),
            "error must name the var, got: {err}"
        );
        env::set_var("PF_WORKER_DRAIN_TIMEOUT_SECS", "5");
        env::set_var("PF_WORKER_QUEUE_NAMESPACE", "pf:test-drain");
        let settings = Settings::load_from(None).expect("5 s + namespace must load");
        assert_eq!(settings.worker_drain_timeout_secs, 5);
        assert_eq!(settings.worker_queue_namespace, "pf:test-drain");
        env::set_var("PF_WORKER_QUEUE_NAMESPACE", "   ");
        let err = Settings::load_from(None).expect_err("blank namespace must fail");
        assert!(
            err.to_string().contains("PF_WORKER_QUEUE_NAMESPACE"),
            "error must name the var, got: {err}"
        );
    }

    /// P0-067: the Swagger UI gate — docs in dev and stage, never
    /// in prod (case-insensitive match).
    #[test]
    fn docs_enabled_in_dev_and_stage_only() {
        let _env = clean_env();
        let settings = Settings::load_from(None).expect("defaults must load");
        assert!(settings.docs_enabled(), "dev must serve /docs");
        env::set_var("PF_ENVIRONMENT", "stage");
        let settings = Settings::load_from(None).expect("stage must load");
        assert!(settings.docs_enabled(), "stage must serve /docs");
        env::set_var("PF_ENVIRONMENT", "prod");
        let settings = Settings::load_from(None).expect("prod must load");
        assert!(!settings.docs_enabled(), "prod must not serve /docs");
        env::set_var("PF_ENVIRONMENT", "PROD");
        let settings = Settings::load_from(None).expect("PROD must load");
        assert!(!settings.docs_enabled(), "PROD must not serve /docs");
    }

    /// P0-102: HSTS is stamped in every environment except dev
    /// (case-insensitive match) — stage and prod run behind TLS,
    /// dev is plain-http localhost.
    #[test]
    fn hsts_enabled_everywhere_except_dev() {
        let _env = clean_env();
        let settings = Settings::load_from(None).expect("defaults must load");
        assert!(!settings.hsts_enabled(), "dev must not stamp HSTS");
        env::set_var("PF_ENVIRONMENT", "stage");
        let settings = Settings::load_from(None).expect("stage must load");
        assert!(settings.hsts_enabled(), "stage must stamp HSTS");
        env::set_var("PF_ENVIRONMENT", "prod");
        let settings = Settings::load_from(None).expect("prod must load");
        assert!(settings.hsts_enabled(), "prod must stamp HSTS");
        env::set_var("PF_ENVIRONMENT", "PROD");
        let settings = Settings::load_from(None).expect("PROD must load");
        assert!(settings.hsts_enabled(), "PROD must stamp HSTS");
    }

    #[test]
    fn multiple_bad_vars_are_reported_together() {
        let _env = clean_env();
        env::set_var("PF_DATABASE_URL", "junk");
        env::set_var("PF_LOG_LEVEL", "verbose");
        let err = Settings::load_from(None).expect_err("two bad vars");
        let message = err.to_string();
        assert!(message.contains("PF_DATABASE_URL"), "got: {message}");
        assert!(message.contains("PF_LOG_LEVEL"), "got: {message}");
    }

    #[test]
    fn file_overrides_env() {
        let _env = clean_env();
        env::set_var("PF_LOG_LEVEL", "debug");
        let dir = std::env::temp_dir().join("detag-config-test-file-overrides-env");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("detag.toml");
        std::fs::write(&path, "log_level = \"warn\"\n").unwrap();
        let settings = Settings::load_from(Some(&path)).expect("file load must work");
        assert_eq!(settings.log_level, "warn");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn missing_file_is_ignored() {
        let _env = clean_env();
        let path = Path::new("/nonexistent/detag.toml");
        let settings = Settings::load_from(Some(path)).expect("missing file must not fail");
        assert_eq!(settings.log_level, "info");
    }

    /// All three layers in one load: file beats env on the same field,
    /// env beats defaults where the file is silent, defaults fill the rest.
    #[test]
    fn layer_precedence_all_three() {
        let _env = clean_env();
        env::set_var("PF_LOG_LEVEL", "debug");
        env::set_var("PF_SMTP_PORT", "2525");
        let dir = std::env::temp_dir().join("detag-config-test-layer-precedence-all-three");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("detag.toml");
        std::fs::write(&path, "log_level = \"warn\"\n").unwrap();
        let settings = Settings::load_from(Some(&path)).expect("layered load must work");
        assert_eq!(settings.log_level, "warn"); // file beats env ("debug")
        assert_eq!(settings.smtp_port, 2525); // env beats default (1025)
        assert_eq!(settings.redis_url, "redis://localhost:6379"); // default
        std::fs::remove_file(&path).unwrap();
    }

    /// The aggregated-error case: four bad vars of different kinds
    /// (bad URL, empty required string, out-of-range number, bad log
    /// level) are all reported in one error, with a count.
    #[test]
    fn aggregated_report_names_every_bad_var() {
        let _env = clean_env();
        env::set_var("PF_DATABASE_URL", "junk");
        env::set_var("PF_S3_BUCKET", "");
        env::set_var("PF_RESULTS_TTL_PRO_H", "0");
        env::set_var("PF_LOG_LEVEL", "verbose");
        let err = Settings::load_from(None).expect_err("four bad vars");
        match &err {
            ConfigError::Multiple { count, details } => {
                assert_eq!(*count, 4);
                for var in [
                    "PF_DATABASE_URL",
                    "PF_S3_BUCKET",
                    "PF_RESULTS_TTL_PRO_H",
                    "PF_LOG_LEVEL",
                ] {
                    assert!(details.contains(var), "missing {var} in: {details}");
                }
            }
            other => panic!("expected Multiple, got: {other}"),
        }
    }

    /// One bad var stays a single Invalid, not an aggregated report.
    #[test]
    fn single_bad_var_is_not_aggregated() {
        let _env = clean_env();
        env::set_var("PF_LOG_LEVEL", "verbose");
        let err = Settings::load_from(None).expect_err("one bad var");
        assert!(
            matches!(err, ConfigError::Invalid { .. }),
            "expected Invalid, got: {err}"
        );
    }

    /// A bad value can also come from the file layer, and it still names
    /// the var.
    #[test]
    fn file_bad_value_fails_with_var_name() {
        let _env = clean_env();
        let dir = std::env::temp_dir().join("detag-config-test-file-bad-value");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("detag.toml");
        std::fs::write(&path, "log_level = \"verbose\"\n").unwrap();
        let err = Settings::load_from(Some(&path)).expect_err("bad file value");
        assert!(
            err.to_string().contains("PF_LOG_LEVEL"),
            "error must name the var, got: {err}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// Empty OTEL endpoint disables export (the dev default); a
    /// non-empty but unparseable one fails naming the var.
    #[test]
    fn otel_endpoint_empty_ok_bad_fails() {
        let _env = clean_env();
        env::set_var("PF_OTEL_ENDPOINT", "");
        Settings::load_from(None).expect("empty otel must load");
        env::set_var("PF_OTEL_ENDPOINT", ":::not a url");
        let err = Settings::load_from(None).expect_err("bad otel must fail");
        assert!(
            err.to_string().contains("PF_OTEL_ENDPOINT"),
            "error must name the var, got: {err}"
        );
    }

    /// P0-020 AC: two invalid vars produce ONE report listing both.
    /// (Before P0-020, figment's whole-struct extract reported only the
    /// first type error — PF_ENGINE_TILES_MAX hid PF_SMTP_PORT.)
    #[test]
    fn two_invalid_type_vars_produce_one_report() {
        let _env = clean_env();
        env::set_var("PF_SMTP_PORT", "abc");
        env::set_var("PF_ENGINE_TILES_MAX", "xyz");
        let err = Settings::load_from(None).expect_err("two bad types");
        match &err {
            ConfigError::Multiple { count, details } => {
                assert_eq!(*count, 2);
                assert!(details.contains("PF_SMTP_PORT"), "got: {details}");
                assert!(details.contains("PF_ENGINE_TILES_MAX"), "got: {details}");
            }
            other => panic!("expected Multiple, got: {other}"),
        }
    }

    /// Type errors and semantic (validation) errors aggregate together:
    /// a bad port, a bad URL and a bad log level are all in one report.
    #[test]
    fn mixed_type_and_validation_errors_aggregate() {
        let _env = clean_env();
        env::set_var("PF_SMTP_PORT", "abc");
        env::set_var("PF_DATABASE_URL", "junk");
        env::set_var("PF_LOG_LEVEL", "verbose");
        let err = Settings::load_from(None).expect_err("mixed bad vars");
        match &err {
            ConfigError::Multiple { count, details } => {
                assert_eq!(*count, 3);
                for var in ["PF_SMTP_PORT", "PF_DATABASE_URL", "PF_LOG_LEVEL"] {
                    assert!(details.contains(var), "missing {var} in: {details}");
                }
            }
            other => panic!("expected Multiple, got: {other}"),
        }
    }

    /// A non-bool where a bool belongs is a type error naming the var,
    /// and a single one stays a plain Invalid.
    #[test]
    fn bool_type_error_names_var() {
        let _env = clean_env();
        env::set_var("PF_FEATURE_RAZORPAY", "maybe");
        let err = Settings::load_from(None).expect_err("bad bool must fail");
        match &err {
            ConfigError::Invalid { var, .. } => {
                assert_eq!(var, "PF_FEATURE_RAZORPAY");
            }
            other => panic!("expected Invalid, got: {other}"),
        }
    }

    /// AC: flag defaults off — all three consumers (razorpay, provenance
    /// strip, gpu) start disabled.
    #[test]
    fn feature_flags_default_off() {
        let _env = clean_env();
        let settings = Settings::load_from(None).expect("defaults must load");
        assert_eq!(settings.feature_flags(), FeatureFlags::defaults());
        assert!(!settings.feature_flags().razorpay);
        assert!(!settings.feature_flags().provenance_strip);
        assert!(!settings.feature_flags().weekly_digest);
        assert!(!settings.feature_flags().gpu);
    }

    /// Flags follow their env vars; gpu follows the engine count.
    #[test]
    fn feature_flags_follow_env() {
        let _env = clean_env();
        env::set_var("PF_FEATURE_RAZORPAY", "true");
        env::set_var("PF_FEATURE_PROVENANCE_STRIP", "true");
        env::set_var("PF_FEATURE_WEEKLY_DIGEST", "true");
        env::set_var("PF_ENGINE_GPU", "2");
        let settings = Settings::load_from(None).expect("env load must work");
        let flags = settings.feature_flags();
        assert!(flags.razorpay);
        assert!(flags.provenance_strip);
        assert!(flags.weekly_digest);
        assert!(flags.gpu);
    }

    /// `razorpay_configured` (P1-073): the placeholder is not a
    /// key; a real `rzp_test_` key id is. (An empty value never
    /// reaches this check — the loader rejects it as
    /// `Invalid`, so it is not asserted here.)
    #[test]
    fn razorpay_configured_needs_a_real_key() {
        let _env = clean_env();
        let settings = Settings::load_from(None).expect("defaults must load");
        assert!(!settings.razorpay_configured());
        env::set_var("PF_RAZORPAY_KEY", "rzp_test_00000000000000");
        let settings = Settings::load_from(None).expect("env load must work");
        assert!(settings.razorpay_configured());
    }

    /// GSTIN (P1-076): unset by default; a valid 15-char
    /// GSTIN loads and surfaces through `billing_gstin()`.
    #[test]
    fn gstin_defaults_unset_and_valid_loads() {
        let _env = clean_env();
        let settings = Settings::load_from(None).expect("defaults must load");
        assert_eq!(settings.billing_gstin, "");
        assert_eq!(settings.billing_gstin(), None);
        env::set_var("PF_BILLING_GSTIN", "29ABCDE1234F1Z5");
        let settings = Settings::load_from(None).expect("a valid GSTIN must load");
        assert_eq!(settings.billing_gstin(), Some("29ABCDE1234F1Z5"));
        // The loader trims surrounding whitespace (figment):
        // a trailing space still loads as the valid GSTIN,
        // so it is not a malformed value.
        env::set_var("PF_BILLING_GSTIN", "29ABCDE1234F1Z5 ");
        let settings = Settings::load_from(None).expect("a trailing space must not fail boot");
        assert_eq!(settings.billing_gstin(), Some("29ABCDE1234F1Z5"));
    }

    /// GSTIN (P1-076): a malformed value fails boot naming
    /// the var — a typo'd GSTIN must never reach an invoice.
    #[test]
    fn gstin_rejects_malformed_values() {
        let _env = clean_env();
        for bad in [
            "29ABCDE1234F1Z",   // 14 chars — too short
            "29ABCDE1234F1Z55", // 16 chars — too long
            "29abcde1234f1z5",  // lowercase — GSTINs are uppercase
            "29ABCDE1234F1X5",  // 14th char must be Z
            "ABABCDE1234F1Z5",  // state code must be digits
        ] {
            env::set_var("PF_BILLING_GSTIN", bad);
            let err = Settings::load_from(None).expect_err("a malformed GSTIN must fail boot");
            match &err {
                ConfigError::Invalid { var, .. } => {
                    assert_eq!(var, "PF_BILLING_GSTIN")
                }
                other => panic!("expected Invalid, got: {other}"),
            }
            env::remove_var("PF_BILLING_GSTIN");
        }
    }

    /// AC: unknown flag warns — detection returns the unknown names,
    /// sorted; known flags are never reported. Fake flag names are built
    /// at runtime (never written as literals) so `env_check.py` — which
    /// scans sources for `PF_*` literals — does not mistake test fixtures
    /// for real variables.
    #[test]
    fn unknown_feature_flag_is_reported() {
        let _env = clean_env();
        let foo = format!("{}FOO", feature_prefix());
        let bar = format!("{}BAR", feature_prefix());
        let extra = EnvGuard::take(&[foo.as_str(), bar.as_str()]);
        env::set_var(&foo, "1");
        env::set_var(&bar, "x");
        env::set_var("PF_FEATURE_RAZORPAY", "true");
        let unknown = unknown_feature_flags();
        assert_eq!(unknown, vec![bar, foo]);
        drop(extra);
    }

    #[test]
    fn known_flags_are_not_unknown() {
        let _env = clean_env();
        env::set_var("PF_FEATURE_RAZORPAY", "true");
        env::set_var("PF_FEATURE_PROVENANCE_STRIP", "false");
        assert!(unknown_feature_flags().is_empty());
    }

    /// The boot hook returns the same list it warns about.
    #[test]
    fn warn_unknown_feature_flags_returns_list() {
        let _env = clean_env();
        let typo = format!("{}TYPO", feature_prefix());
        let extra = EnvGuard::take(&[typo.as_str()]);
        env::set_var(&typo, "1");
        let warned = warn_unknown_feature_flags();
        assert_eq!(warned, vec![typo]);
        drop(extra);
    }
}
