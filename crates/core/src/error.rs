//! detag-core::error — error taxonomy (P0-017, NFR-52).
//!
//! `AppError` is the single error type the api and worker map to HTTP
//! responses. Every variant carries a stable `PF-` code in the ranges
//! from the api spec (`docs/03-ARCHITECTURE/03-api-spec.md`):
//!
//! | Range | Area |
//! | --- | --- |
//! | PF-1xxx | auth / session |
//! | PF-2xxx | upload / media (+ request validation, see below) |
//! | PF-3xxx | quota / billing (+ rate limiting) |
//! | PF-4xxx | engine / quality / compliance |
//! | PF-5xxx | system |
//!
//! Codes marked **kit** are defined by the kit (phase docs / api spec /
//! compliance doc) and must never be renumbered. Codes marked
//! **taxonomy** fill gaps the kit leaves (generic 401/403/404/409/400/
//! 429/500 cases every API needs); they use free numbers inside the
//! documented ranges and are recorded here so the phase that first uses
//! one can ratify it without a renumber.
//!
//! Responses are RFC 7807 `application/problem+json`:
//! `{ "type": "https://docs.pureframe.dev/errors/PF-2001",
//!    "title": "unsupported_media_type", "status": 415,
//!    "code": "PF-2001", "detail": "...", "request_id": "01J..." }`
//!
//! **Profiles and leaking.** `Profile::Production` never puts
//! caller-supplied detail into the body: the body gets the variant's
//! static, safe `default_detail`, and the caller detail is emitted to
//! `tracing` only (trace-only) — redacted first (P0-032), because
//! callers may pass user-controlled text. `Profile::Development` shows
//! the caller detail. There is no third option — a new profile that
//! leaks must be a deliberate code change, not a config slip.

use crate::telemetry::redact;
use serde::Serialize;
use thiserror::Error;

/// Which error profile a response is rendered in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// Caller detail is shown in the body (local dev only).
    Development,
    /// Caller detail goes to `tracing` only; the body gets the variant's
    /// static safe detail. This is the only profile production may use.
    Production,
}

/// One failed field in a 422 validation rejection (P0-101).
///
/// Serialized as an element of `Problem.field_errors`. The `message`
/// is generic by design — it never echoes the offending value — so
/// the list is safe to show in production, unlike `detail` (which
/// stays the variant's static safe text in production).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct FieldError {
    /// The request field that failed, e.g. `email`.
    pub field: String,
    /// Stable machine code, e.g. `invalid_email` — one per rule,
    /// documented where the rule lives (`detag-validator`).
    pub code: String,
    /// Human-readable message, e.g. `must be a valid email address`.
    pub message: String,
}

impl FieldError {
    pub fn new(
        field: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            field: field.into(),
            code: code.into(),
            message: message.into(),
        }
    }
}

/// RFC 7807 problem body, as served by the api (`application/problem+json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct Problem {
    /// `https://docs.pureframe.dev/errors/<code>` (kit URL, verbatim).
    #[serde(rename = "type")]
    pub problem_type: String,
    /// Snake-case machine title, e.g. `unsupported_media_type`.
    pub title: String,
    /// HTTP status code.
    pub status: u16,
    /// Stable `PF-` code, e.g. `PF-2001`.
    pub code: String,
    /// Human-readable detail. In production this is always the variant's
    /// static safe detail — never caller-supplied internals.
    pub detail: String,
    /// Echoed request id (UUIDv7); omitted when the caller has none yet
    /// (request-id middleware lands in P0-019).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Per-field failures (P0-101). Present only on validation
    /// rejections (422 `PF-2002`) and on hint rejections
    /// (400 `PF-2008`, P2-093 — the one 400 that carries
    /// them, so the web console can highlight the exact
    /// hint field); omitted otherwise, so every other error
    /// body keeps exactly the RFC 7807 fields the contract
    /// test locks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field_errors: Option<Vec<FieldError>>,
    /// Plan-matrix link (P1-054, FR-P-06). Present ONLY on quota
    /// denials (`PF-3001` / `PF-3002` / `PF-3008`) — the
    /// `{PF_PUBLIC_BASE_URL}/plans` URL the client links when it
    /// renders the 429. Omitted everywhere else, so every other
    /// error body keeps exactly the RFC 7807 fields the contract
    /// test locks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade_url: Option<String>,
}

impl Problem {
    /// Serialize the body the way the api serves it.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("Problem is always serializable")
    }

    /// Attach per-field failures (validation rejections only).
    pub fn with_field_errors(mut self, errors: Vec<FieldError>) -> Self {
        self.field_errors = Some(errors);
        self
    }

    /// Attach the plan-matrix link (quota denials only, P1-054).
    pub fn with_upgrade_url(mut self, url: impl Into<String>) -> Self {
        self.upgrade_url = Some(url.into());
        self
    }
}

/// The application's error taxonomy. Unit variants on purpose: the
/// caller supplies diagnostic detail at the mapping site, and the
/// profile decides whether the body may show it.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AppError {
    // -- PF-1xxx auth / session -------------------------------------------
    /// Taxonomy: no usable credentials (missing/invalid token). PF-1001, 401.
    #[error("unauthenticated")]
    Unauthenticated,
    /// Taxonomy: authenticated but not allowed (wrong role / not owner).
    /// PF-1002, 403.
    #[error("forbidden")]
    Forbidden,
    /// P1-008: the account is suspended — login is refused after
    /// a correct password (a wrong password is still the generic
    /// 401, so probing an address learns nothing new). PF-1003,
    /// 403. The code is assigned here (the PF-1003 slot was free).
    #[error("account suspended")]
    AccountSuspended,
    /// P1-091: the account was terminated by an admin — login
    /// is refused after a correct password (a wrong password
    /// is still the generic 401, so probing an address learns
    /// nothing new). PF-1004, 403. The code is assigned here
    /// (the PF-1004 slot was free).
    #[error("account terminated")]
    AccountTerminated,
    /// Kit: refresh-token reuse detected; all sessions revoked. PF-1007, 401.
    #[error("refresh token reuse detected; all sessions revoked")]
    RefreshReuse,
    /// P1-004: too many failed logins — the account (or the
    /// client IP) is temporarily locked. PF-1008, 423. The
    /// code is assigned here (the PF-1008 slot was free); the
    /// lockout response also carries `Retry-After` with the
    /// seconds until the lock lifts (like the 429s).
    #[error("account locked")]
    AccountLocked,
    /// Kit: email verification required before job creation. PF-1009, 403.
    #[error("email not verified")]
    EmailNotVerified,
    /// Kit: JWT is malformed or its signature does not verify. PF-1010, 401.
    #[error("invalid token")]
    InvalidToken,
    /// Kit: JWT is well-formed but past its expiry. PF-1011, 401.
    #[error("expired token")]
    ExpiredToken,

    // -- PF-2xxx upload / media (+ request validation) --------------------
    /// Kit: magic bytes / kind not accepted (api-spec example).
    /// PF-2001, 415.
    #[error("unsupported media type")]
    UnsupportedMediaType,
    /// Taxonomy: request body / params fail validation. PF-2002, 422
    /// (P0-101: validation failures are 422, not 400 — a syntactically
    /// valid request the server understands but cannot accept).
    #[error("validation failed")]
    ValidationFailed,
    /// Kit: body / upload exceeds the route or plan byte cap.
    /// PF-2003, 413.
    #[error("payload too large")]
    PayloadTooLarge,
    /// Kit: part sha256 mismatch on multipart complete. PF-2004, 400.
    #[error("part checksum mismatch")]
    PartChecksumMismatch,
    /// Kit: image dimensions exceed the intake cap (8000x8000 / pixel
    /// budget). PF-2005, 413.
    #[error("dimensions exceeded")]
    DimensionsExceeded,
    /// Kit: zip bomb inside a batch ZIP. PF-2006, 400.
    #[error("archive rejected")]
    ArchiveRejected,
    /// Kit: decode budget breach before full decode (huge image).
    /// PF-2007, 413.
    #[error("decode budget exceeded")]
    DecodeBudgetExceeded,
    /// Kit: mask hints invalid (bounds, max 50). PF-2008, 400.
    #[error("invalid hints")]
    InvalidHints,
    /// Kit: result URL past expires_at. PF-2009, 410.
    #[error("result expired")]
    ResultExpired,
    /// Taxonomy: the addressed resource does not exist. PF-2010, 404.
    #[error("not found")]
    NotFound,
    /// Taxonomy: conflicts with current state (e.g. duplicate email,
    /// idempotency-key payload mismatch). PF-2011, 409.
    #[error("conflict")]
    Conflict,
    /// Kit: a plan with subscriptions cannot be removed (P1-056).
    /// PF-2012, 409 — the next free PF-2xxx slot. Covers live
    /// (`trialing`/`active`) subscriptions and historical ones
    /// alike: `plan_id` is `ON DELETE RESTRICT`, so even a plan
    /// whose subscriptions are all `past_due` / `canceled`
    /// cannot be deleted at the DB level.
    #[error("plan has subscriptions")]
    PlanHasSubscriptions,
    /// Kit (P1-063, FR-P-04): a provider webhook's signature does
    /// not verify (missing header, wrong secret, tampered body,
    /// stale timestamp). PF-2013, 400 — the next free PF-2xxx
    /// slot. Stripe's own guidance is 400 for a bad signature;
    /// the receiver answers 4xx ONLY on a bad signature (a
    /// verified event that is unknown or unmappable is 200, so
    /// the provider stops retrying).
    #[error("webhook signature verification failed")]
    WebhookSignatureInvalid,

    // -- PF-3xxx quota / billing (+ rate limiting) ------------------------
    /// Kit: image quota exhausted (pre-check). PF-3001, 429.
    #[error("image quota exceeded")]
    QuotaImagesExceeded,
    /// Kit: video-seconds quota exhausted (pre-check). PF-3002, 429.
    #[error("video seconds quota exceeded")]
    QuotaVideoSecondsExceeded,
    /// Kit: per-plan concurrency cap reached (pre-check, P1-051).
    /// PF-3008, 429. The next free PF-3xxx slot (3003–3007 are
    /// taken); the detail carries the FR-P-06 upgrade hint, like
    /// PF-3001/3002 — PF-3005 (`queue_full`) is the system-wide
    /// queue signal and must NOT stand in for a per-user plan
    /// cap (its detail has no upgrade hint). ADR-0026.
    #[error("concurrency limit reached")]
    QuotaConcurrencyExceeded,
    /// Kit: plan does not entitle the requested feature. PF-3003, 403.
    #[error("feature not entitled")]
    FeatureNotEntitled,
    /// Kit: job retry attempts capped at 3. PF-3004, 409.
    #[error("retry attempts exceeded")]
    RetryAttemptsExceeded,
    /// Kit: queue depth over threshold on job create. PF-3005, 429.
    #[error("queue full")]
    QueueFull,
    /// Kit: user storage headroom exhausted. PF-3006, 429.
    #[error("storage headroom exceeded")]
    StorageHeadroomExceeded,
    /// Taxonomy: rate-limit overage (429 + problem+json). PF-3007, 429.
    #[error("rate limited")]
    RateLimited,

    // -- PF-4xxx engine / quality / compliance ----------------------------
    /// Kit: job created without the ownership attestation. PF-4001, 403.
    #[error("attestation missing")]
    AttestationMissing,
    /// Kit: output failed the quality gates (SSIM/PSNR/VMAF). PF-4002, 422.
    #[error("quality gate failed")]
    QualityGateFailed,
    /// Kit: per-job RSS budget breached; fails fast, never OOM-kills.
    /// PF-4005, 500.
    #[error("resource budget exceeded")]
    ResourceBudgetExceeded,
    /// Kit: unmasked pixels not bit-exact after roundtrip, or post-encode
    /// decode-back mismatch — a pipeline bug, never user degradation.
    /// PF-4006, 500.
    #[error("roundtrip mismatch")]
    RoundtripMismatch,
    /// Kit: post-encode ffprobe mismatch (resolution/fps/duration).
    /// PF-4007, 500.
    #[error("output mismatch")]
    OutputMismatch,
    /// Kit: provenance strip denied (flag / legal gate / attestation /
    /// second consent missing). PF-4101, 403.
    #[error("provenance strip denied")]
    ProvenanceStripDenied,

    // -- PF-5xxx system ----------------------------------------------------
    /// Taxonomy: unexpected internal failure. PF-5000, 500.
    #[error("internal error")]
    Internal,
    /// Kit: database unavailable; in-flight work fails fast. PF-5001, 503.
    #[error("database unavailable")]
    DatabaseUnavailable,
    /// Kit (P0-051): Redis/cache unavailable — failover mapping for
    /// every Redis failure (pool checkout, command, pubsub). PF-5003,
    /// 503. Callers fail fast with a typed 503 instead of matching
    /// on provider error strings; the provider detail never reaches
    /// the problem body (see `default_detail`).
    #[error("cache unavailable")]
    CacheUnavailable,
    /// Kit: state-machine transition not allowed from the current state.
    /// PF-5002, 409.
    #[error("invalid state transition")]
    InvalidStateTransition,
    /// Kit (P0-064): route exists in the table but its handler is
    /// not implemented yet (Phase 0 stub). PF-5004, 501.
    #[error("not implemented")]
    NotImplemented,
    /// Kit (P1-061): the billing provider is not configured
    /// (no Stripe secret key in settings) — the billing
    /// endpoint cannot run. PF-5005, 503. A misconfigured
    /// key (wrong prefix, live key without the owner flag)
    /// maps here too: the provider refuses to exist, so from
    /// the caller's view billing is not configured.
    #[error("billing provider not configured")]
    BillingNotConfigured,
}

impl AppError {
    /// Stable `PF-` code.
    pub fn code(&self) -> &'static str {
        use AppError::*;
        match self {
            Unauthenticated => "PF-1001",
            Forbidden => "PF-1002",
            AccountSuspended => "PF-1003",
            AccountTerminated => "PF-1004",
            RefreshReuse => "PF-1007",
            AccountLocked => "PF-1008",
            EmailNotVerified => "PF-1009",
            InvalidToken => "PF-1010",
            ExpiredToken => "PF-1011",
            UnsupportedMediaType => "PF-2001",
            ValidationFailed => "PF-2002",
            PayloadTooLarge => "PF-2003",
            PartChecksumMismatch => "PF-2004",
            DimensionsExceeded => "PF-2005",
            ArchiveRejected => "PF-2006",
            DecodeBudgetExceeded => "PF-2007",
            InvalidHints => "PF-2008",
            ResultExpired => "PF-2009",
            NotFound => "PF-2010",
            Conflict => "PF-2011",
            PlanHasSubscriptions => "PF-2012",
            WebhookSignatureInvalid => "PF-2013",
            QuotaImagesExceeded => "PF-3001",
            QuotaVideoSecondsExceeded => "PF-3002",
            QuotaConcurrencyExceeded => "PF-3008",
            FeatureNotEntitled => "PF-3003",
            RetryAttemptsExceeded => "PF-3004",
            QueueFull => "PF-3005",
            StorageHeadroomExceeded => "PF-3006",
            RateLimited => "PF-3007",
            AttestationMissing => "PF-4001",
            QualityGateFailed => "PF-4002",
            ResourceBudgetExceeded => "PF-4005",
            RoundtripMismatch => "PF-4006",
            OutputMismatch => "PF-4007",
            ProvenanceStripDenied => "PF-4101",
            Internal => "PF-5000",
            DatabaseUnavailable => "PF-5001",
            CacheUnavailable => "PF-5003",
            InvalidStateTransition => "PF-5002",
            NotImplemented => "PF-5004",
            BillingNotConfigured => "PF-5005",
        }
    }

    /// HTTP status for the response carrying this error.
    pub fn status(&self) -> u16 {
        use AppError::*;
        match self {
            Unauthenticated => 401,
            Forbidden => 403,
            AccountSuspended => 403,
            AccountTerminated => 403,
            RefreshReuse => 401,
            AccountLocked => 423,
            EmailNotVerified => 403,
            InvalidToken => 401,
            ExpiredToken => 401,
            UnsupportedMediaType => 415,
            ValidationFailed => 422,
            PayloadTooLarge => 413,
            PartChecksumMismatch => 400,
            DimensionsExceeded => 413,
            ArchiveRejected => 400,
            DecodeBudgetExceeded => 413,
            InvalidHints => 400,
            ResultExpired => 410,
            NotFound => 404,
            Conflict => 409,
            PlanHasSubscriptions => 409,
            WebhookSignatureInvalid => 400,
            QuotaImagesExceeded => 429,
            QuotaVideoSecondsExceeded => 429,
            QuotaConcurrencyExceeded => 429,
            FeatureNotEntitled => 403,
            RetryAttemptsExceeded => 409,
            QueueFull => 429,
            StorageHeadroomExceeded => 429,
            RateLimited => 429,
            AttestationMissing => 403,
            QualityGateFailed => 422,
            ResourceBudgetExceeded => 500,
            RoundtripMismatch => 500,
            OutputMismatch => 500,
            ProvenanceStripDenied => 403,
            Internal => 500,
            DatabaseUnavailable => 503,
            CacheUnavailable => 503,
            InvalidStateTransition => 409,
            NotImplemented => 501,
            BillingNotConfigured => 503,
        }
    }

    /// Snake-case machine title for the problem body.
    pub fn title(&self) -> &'static str {
        use AppError::*;
        match self {
            Unauthenticated => "unauthenticated",
            Forbidden => "forbidden",
            AccountSuspended => "account_suspended",
            AccountTerminated => "account_terminated",
            RefreshReuse => "refresh_token_reused",
            AccountLocked => "account_locked",
            EmailNotVerified => "email_not_verified",
            InvalidToken => "invalid_token",
            ExpiredToken => "expired_token",
            UnsupportedMediaType => "unsupported_media_type",
            ValidationFailed => "validation_failed",
            PayloadTooLarge => "payload_too_large",
            PartChecksumMismatch => "part_checksum_mismatch",
            DimensionsExceeded => "dimensions_exceeded",
            ArchiveRejected => "archive_rejected",
            DecodeBudgetExceeded => "decode_budget_exceeded",
            InvalidHints => "invalid_hints",
            ResultExpired => "result_expired",
            NotFound => "not_found",
            Conflict => "conflict",
            PlanHasSubscriptions => "plan_has_subscriptions",
            WebhookSignatureInvalid => "webhook_signature_invalid",
            QuotaImagesExceeded => "quota_images_exceeded",
            QuotaVideoSecondsExceeded => "quota_video_seconds_exceeded",
            QuotaConcurrencyExceeded => "quota_concurrency_exceeded",
            FeatureNotEntitled => "feature_not_entitled",
            RetryAttemptsExceeded => "retry_attempts_exceeded",
            QueueFull => "queue_full",
            StorageHeadroomExceeded => "storage_headroom_exceeded",
            RateLimited => "rate_limited",
            AttestationMissing => "attestation_missing",
            QualityGateFailed => "quality_gate_failed",
            ResourceBudgetExceeded => "resource_budget_exceeded",
            RoundtripMismatch => "roundtrip_mismatch",
            OutputMismatch => "output_mismatch",
            ProvenanceStripDenied => "provenance_strip_denied",
            Internal => "internal_error",
            DatabaseUnavailable => "database_unavailable",
            CacheUnavailable => "cache_unavailable",
            InvalidStateTransition => "invalid_state_transition",
            NotImplemented => "not_implemented",
            BillingNotConfigured => "billing_not_configured",
        }
    }

    /// Static, safe detail for the body. This is what production shows:
    /// useful to the caller, free of internals (no paths, ids, SQL,
    /// provider messages). Caller-supplied diagnostics are dev-only.
    pub fn default_detail(&self) -> &'static str {
        use AppError::*;
        match self {
            Unauthenticated => "authentication is required for this resource",
            Forbidden => "you do not have permission for this resource",
            AccountSuspended => "this account is suspended",
            AccountTerminated => "this account is terminated",
            RefreshReuse => "refresh token reuse detected; all sessions have been revoked",
            AccountLocked => {
                "this account is temporarily locked after too many failed login attempts"
            }
            EmailNotVerified => "email verification is required before creating jobs",
            InvalidToken => "the access token is invalid",
            ExpiredToken => "the access token has expired",
            UnsupportedMediaType => "this media type is not accepted",
            ValidationFailed => "the request failed validation",
            PayloadTooLarge => "the request exceeds the size limit",
            PartChecksumMismatch => "an upload part failed its checksum",
            DimensionsExceeded => "the image dimensions exceed the limit",
            ArchiveRejected => "the archive was rejected",
            DecodeBudgetExceeded => "the image is too large to decode",
            InvalidHints => "the mask hints are invalid",
            ResultExpired => "the result has expired",
            NotFound => "the requested resource was not found",
            Conflict => "the request conflicts with the current state",
            PlanHasSubscriptions => "plan has subscriptions and cannot be removed",
            WebhookSignatureInvalid => "the webhook signature could not be verified",
            QuotaImagesExceeded => "image quota exceeded; upgrade your plan for more",
            QuotaVideoSecondsExceeded => "video-seconds quota exceeded; upgrade your plan for more",
            QuotaConcurrencyExceeded => "concurrency limit reached; upgrade your plan for more",
            FeatureNotEntitled => "your plan does not include this feature; upgrade to use it",
            RetryAttemptsExceeded => "the retry limit for this job was reached",
            QueueFull => "the system is busy; retry shortly",
            StorageHeadroomExceeded => "storage headroom exceeded; free space or upgrade your plan",
            RateLimited => "too many requests; retry after the reset window",
            AttestationMissing => "an ownership attestation is required to create this job",
            QualityGateFailed => "the output failed the quality gates; see the job report",
            ResourceBudgetExceeded => "the job exceeded its resource budget and was stopped",
            RoundtripMismatch => "the pipeline produced an inconsistent result; the job failed",
            OutputMismatch => "the encoded output did not match expectations",
            ProvenanceStripDenied => "provenance stripping is not enabled for this request",
            Internal => "an internal error occurred",
            DatabaseUnavailable => "the database is temporarily unavailable",
            CacheUnavailable => "the cache is temporarily unavailable",
            InvalidStateTransition => "this transition is not allowed",
            NotImplemented => "this endpoint is not implemented yet",
            BillingNotConfigured => "billing is not configured",
        }
    }

    /// Render the RFC 7807 body. `detail` is caller-supplied diagnostic
    /// text: shown in development, replaced by `default_detail` (and sent
    /// to tracing) in production. `request_id` is echoed when known.
    pub fn to_problem(
        &self,
        profile: Profile,
        request_id: Option<&str>,
        detail: Option<&str>,
    ) -> Problem {
        let detail = match profile {
            Profile::Development => detail.unwrap_or_else(|| self.default_detail()).to_string(),
            Profile::Production => {
                if let Some(d) = detail {
                    // Trace-only: internals never reach the body.
                    // Redacted first — callers may pass user-controlled
                    // text (emails, tokens, IPs) as diagnostic detail.
                    tracing::error!(
                        code = self.code(),
                        detail = %redact(d),
                        "error detail withheld from production response"
                    );
                }
                self.default_detail().to_string()
            }
        };
        Problem {
            problem_type: format!("https://docs.pureframe.dev/errors/{}", self.code()),
            title: self.title().to_string(),
            status: self.status(),
            code: self.code().to_string(),
            detail,
            request_id: request_id.map(str::to_string),
            // Per-field failures attach via `with_field_errors` (P0-101).
            field_errors: None,
            // The plan-matrix link attaches via `with_upgrade_url`
            // (P1-054, quota denials only).
            upgrade_url: None,
        }
    }
}

/// Failover mapping (P0-051): any Redis failure surfaces as the
/// typed `CacheUnavailable` (PF-5003, 503) so callers can fail fast
/// without matching on provider error strings. The provider error
/// is deliberately discarded — its detail may contain hostnames or
/// credentials, and `to_problem` never shows it in production.
/// Module-level errors map the same way: their `Pool`/`Redis`
/// variants are failover, everything else is a caller/programmer
/// error and becomes `Internal`.
impl From<deadpool_redis::PoolError> for AppError {
    fn from(_: deadpool_redis::PoolError) -> Self {
        AppError::CacheUnavailable
    }
}

impl From<deadpool_redis::redis::RedisError> for AppError {
    fn from(_: deadpool_redis::redis::RedisError) -> Self {
        AppError::CacheUnavailable
    }
}

impl From<crate::redis::cache::CacheError> for AppError {
    fn from(err: crate::redis::cache::CacheError) -> Self {
        match err {
            crate::redis::cache::CacheError::Pool(_)
            | crate::redis::cache::CacheError::Redis(_) => AppError::CacheUnavailable,
            _ => AppError::Internal,
        }
    }
}

impl From<crate::redis::ratelimit::RateLimitError> for AppError {
    fn from(err: crate::redis::ratelimit::RateLimitError) -> Self {
        match err {
            crate::redis::ratelimit::RateLimitError::Pool(_)
            | crate::redis::ratelimit::RateLimitError::Redis(_) => AppError::CacheUnavailable,
            _ => AppError::Internal,
        }
    }
}

impl From<crate::redis::pubsub::PubSubError> for AppError {
    fn from(err: crate::redis::pubsub::PubSubError) -> Self {
        match err {
            crate::redis::pubsub::PubSubError::Pool(_)
            | crate::redis::pubsub::PubSubError::Redis(_) => AppError::CacheUnavailable,
            _ => AppError::Internal,
        }
    }
}

/// Tampered-cursor mapping (P0-068): a cursor that does not decode
/// is a client error — PF-2002, 422 — never a 500.
impl From<crate::pagination::PaginationError> for AppError {
    fn from(_: crate::pagination::PaginationError) -> Self {
        AppError::ValidationFailed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every variant, for the mapping table test.
    fn all_variants() -> Vec<AppError> {
        use AppError::*;
        vec![
            Unauthenticated,
            Forbidden,
            AccountSuspended,
            AccountTerminated,
            RefreshReuse,
            AccountLocked,
            EmailNotVerified,
            InvalidToken,
            ExpiredToken,
            UnsupportedMediaType,
            ValidationFailed,
            PayloadTooLarge,
            PartChecksumMismatch,
            DimensionsExceeded,
            ArchiveRejected,
            DecodeBudgetExceeded,
            InvalidHints,
            ResultExpired,
            NotFound,
            Conflict,
            PlanHasSubscriptions,
            WebhookSignatureInvalid,
            QuotaImagesExceeded,
            QuotaVideoSecondsExceeded,
            QuotaConcurrencyExceeded,
            FeatureNotEntitled,
            RetryAttemptsExceeded,
            QueueFull,
            StorageHeadroomExceeded,
            RateLimited,
            AttestationMissing,
            QualityGateFailed,
            ResourceBudgetExceeded,
            RoundtripMismatch,
            OutputMismatch,
            ProvenanceStripDenied,
            Internal,
            DatabaseUnavailable,
            CacheUnavailable,
            InvalidStateTransition,
            NotImplemented,
            BillingNotConfigured,
        ]
    }

    /// AC: each variant maps to a status + code + title. The full
    /// expected-value table lives in P0-018; here every variant must at
    /// least produce a well-formed mapping in its documented range.
    #[test]
    fn every_variant_maps_to_status_code_title() {
        let variants = all_variants();
        assert_eq!(variants.len(), 42, "a variant was added without a test");
        for err in &variants {
            let code = err.code();
            let status = err.status();
            let title = err.title();
            assert!(code.starts_with("PF-"), "{code}");
            assert!((100..600).contains(&status), "{code}: {status}");
            assert!(
                !title.is_empty()
                    && title
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c == '_' || c.is_ascii_digit()),
                "{code}: bad title {title}"
            );
            // Code range matches the variant's area.
            let n: u32 = code[3..].parse().expect("numeric code");
            match err {
                AppError::Unauthenticated
                | AppError::Forbidden
                | AppError::AccountSuspended
                | AppError::AccountTerminated
                | AppError::RefreshReuse
                | AppError::AccountLocked
                | AppError::EmailNotVerified
                | AppError::InvalidToken
                | AppError::ExpiredToken => assert!((1000..2000).contains(&n)),
                AppError::UnsupportedMediaType
                | AppError::ValidationFailed
                | AppError::PayloadTooLarge
                | AppError::PartChecksumMismatch
                | AppError::DimensionsExceeded
                | AppError::ArchiveRejected
                | AppError::DecodeBudgetExceeded
                | AppError::InvalidHints
                | AppError::ResultExpired
                | AppError::NotFound
                | AppError::Conflict
                | AppError::PlanHasSubscriptions
                | AppError::WebhookSignatureInvalid => assert!((2000..3000).contains(&n)),
                AppError::QuotaImagesExceeded
                | AppError::QuotaVideoSecondsExceeded
                | AppError::QuotaConcurrencyExceeded
                | AppError::FeatureNotEntitled
                | AppError::RetryAttemptsExceeded
                | AppError::QueueFull
                | AppError::StorageHeadroomExceeded
                | AppError::RateLimited => assert!((3000..4000).contains(&n)),
                AppError::AttestationMissing
                | AppError::QualityGateFailed
                | AppError::ResourceBudgetExceeded
                | AppError::RoundtripMismatch
                | AppError::OutputMismatch
                | AppError::ProvenanceStripDenied => {
                    assert!((4000..5000).contains(&n))
                }
                AppError::Internal
                | AppError::DatabaseUnavailable
                | AppError::CacheUnavailable
                | AppError::InvalidStateTransition
                | AppError::NotImplemented
                | AppError::BillingNotConfigured => {
                    assert!((5000..6000).contains(&n))
                }
            }
            // The kit-defined codes are exactly the ones the kit names.
            assert!(!err.default_detail().is_empty());
        }
    }

    /// Spot-check the kit-pinned mappings the api spec names explicitly.
    #[test]
    fn kit_pinned_mappings() {
        assert_eq!(AppError::UnsupportedMediaType.code(), "PF-2001");
        assert_eq!(AppError::UnsupportedMediaType.status(), 415);
        assert_eq!(
            AppError::UnsupportedMediaType.title(),
            "unsupported_media_type"
        );
        assert_eq!(AppError::RefreshReuse.code(), "PF-1007");
        assert_eq!(AppError::QualityGateFailed.code(), "PF-4002");
        assert_eq!(AppError::QualityGateFailed.status(), 422);
        assert_eq!(AppError::DatabaseUnavailable.code(), "PF-5001");
        assert_eq!(AppError::InvalidStateTransition.code(), "PF-5002");
    }

    /// AC: prod body shape — RFC 7807 fields present, caller detail
    /// withheld, static safe detail shown, no internals anywhere.
    #[test]
    fn prod_body_never_leaks_internals() {
        let secret = "postgres://pf:SECRET@localhost/db internal trace";
        let problem = AppError::DatabaseUnavailable.to_problem(
            Profile::Production,
            Some("01JREQUESTID"),
            Some(secret),
        );
        assert_eq!(problem.status, 503);
        assert_eq!(problem.code, "PF-5001");
        assert_eq!(problem.title, "database_unavailable");
        assert_eq!(
            problem.problem_type,
            "https://docs.pureframe.dev/errors/PF-5001"
        );
        assert_eq!(problem.detail, "the database is temporarily unavailable");
        assert!(
            !problem.detail.contains("SECRET"),
            "leaked: {}",
            problem.detail
        );
        assert_eq!(problem.request_id.as_deref(), Some("01JREQUESTID"));
        // And the JSON shape carries exactly the RFC fields.
        let json = problem.to_json();
        assert_eq!(json["type"], "https://docs.pureframe.dev/errors/PF-5001");
        assert_eq!(json["status"], 503);
        assert_eq!(json["code"], "PF-5001");
        assert_eq!(json["detail"], "the database is temporarily unavailable");
        assert_eq!(json["request_id"], "01JREQUESTID");
    }

    /// The plan-matrix link (P1-054): absent by default, present
    /// exactly when attached — and only the link is added, so a
    /// denial body is the golden body plus `upgrade_url`.
    #[test]
    fn upgrade_url_present_only_when_attached() {
        let plain = AppError::QuotaImagesExceeded.to_problem(Profile::Production, None, None);
        assert!(plain.upgrade_url.is_none());
        assert!(plain.to_json().get("upgrade_url").is_none());

        let linked = AppError::QuotaImagesExceeded
            .to_problem(Profile::Production, None, None)
            .with_upgrade_url("http://localhost:8080/plans");
        let json = linked.to_json();
        assert_eq!(json["upgrade_url"], "http://localhost:8080/plans");
        assert_eq!(json["code"], "PF-3001");
        assert_eq!(
            json["detail"],
            "image quota exceeded; upgrade your plan for more"
        );
    }

    /// Dev shows the caller detail; request_id is omitted when unknown.
    #[test]
    fn dev_body_shows_caller_detail() {
        let problem = AppError::ValidationFailed.to_problem(
            Profile::Development,
            None,
            Some("field 'email': not an email address"),
        );
        assert_eq!(problem.status, 422);
        assert_eq!(problem.detail, "field 'email': not an email address");
        assert!(problem.request_id.is_none());
        assert!(problem.to_json().get("request_id").is_none());
    }

    /// P0-101: a validation rejection carries `field_errors` — one
    /// entry per failed field — and the status is 422. Bodies without
    /// field errors omit the member entirely (the contract test locks
    /// the exact RFC fields for every other error).
    #[test]
    fn validation_problem_carries_field_errors() {
        let problem = AppError::ValidationFailed
            .to_problem(Profile::Production, Some("01JREQUESTID"), None)
            .with_field_errors(vec![
                FieldError::new("email", "invalid_email", "must be a valid email address"),
                FieldError::new(
                    "filename",
                    "invalid_filename",
                    "must not contain path separators",
                ),
            ]);
        assert_eq!(problem.status, 422);
        assert_eq!(problem.code, "PF-2002");
        assert_eq!(problem.detail, "the request failed validation");
        let json = problem.to_json();
        let errors = json["field_errors"]
            .as_array()
            .expect("field_errors is a list");
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0]["field"], "email");
        assert_eq!(errors[0]["code"], "invalid_email");
        assert_eq!(errors[0]["message"], "must be a valid email address");
        assert_eq!(errors[1]["field"], "filename");
        // And a problem without field errors has no such member.
        let plain = AppError::NotFound.to_problem(Profile::Production, None, None);
        assert!(plain.to_json().get("field_errors").is_none());
    }

    /// No caller detail: both profiles fall back to the safe default.
    #[test]
    fn no_detail_falls_back_to_default() {
        for profile in [Profile::Development, Profile::Production] {
            let problem = AppError::NotFound.to_problem(profile, None, None);
            assert_eq!(problem.detail, "the requested resource was not found");
        }
    }

    // -- P0-018: variant-to-response table test ---------------------------
    //
    // This table is the independent oracle for the mapping: every row is
    // typed by hand from the api spec + the P0-017 design decisions. If a
    // match arm in code()/status()/title()/default_detail() drifts, this
    // test fails on the exact row. Add a row here for every new variant
    // (the count assertion enforces it).

    /// (variant, code, status, title, default detail) for all variants.
    fn response_table() -> Vec<(AppError, &'static str, u16, &'static str, &'static str)> {
        use AppError::*;
        vec![
            (
                Unauthenticated,
                "PF-1001",
                401,
                "unauthenticated",
                "authentication is required for this resource",
            ),
            (
                Forbidden,
                "PF-1002",
                403,
                "forbidden",
                "you do not have permission for this resource",
            ),
            (
                AccountSuspended,
                "PF-1003",
                403,
                "account_suspended",
                "this account is suspended",
            ),
            (
                AccountTerminated,
                "PF-1004",
                403,
                "account_terminated",
                "this account is terminated",
            ),
            (
                RefreshReuse,
                "PF-1007",
                401,
                "refresh_token_reused",
                "refresh token reuse detected; all sessions have been revoked",
            ),
            (
                AccountLocked,
                "PF-1008",
                423,
                "account_locked",
                "this account is temporarily locked after too many failed login attempts",
            ),
            (
                EmailNotVerified,
                "PF-1009",
                403,
                "email_not_verified",
                "email verification is required before creating jobs",
            ),
            (
                InvalidToken,
                "PF-1010",
                401,
                "invalid_token",
                "the access token is invalid",
            ),
            (
                ExpiredToken,
                "PF-1011",
                401,
                "expired_token",
                "the access token has expired",
            ),
            (
                UnsupportedMediaType,
                "PF-2001",
                415,
                "unsupported_media_type",
                "this media type is not accepted",
            ),
            (
                ValidationFailed,
                "PF-2002",
                422,
                "validation_failed",
                "the request failed validation",
            ),
            (
                PayloadTooLarge,
                "PF-2003",
                413,
                "payload_too_large",
                "the request exceeds the size limit",
            ),
            (
                PartChecksumMismatch,
                "PF-2004",
                400,
                "part_checksum_mismatch",
                "an upload part failed its checksum",
            ),
            (
                DimensionsExceeded,
                "PF-2005",
                413,
                "dimensions_exceeded",
                "the image dimensions exceed the limit",
            ),
            (
                ArchiveRejected,
                "PF-2006",
                400,
                "archive_rejected",
                "the archive was rejected",
            ),
            (
                DecodeBudgetExceeded,
                "PF-2007",
                413,
                "decode_budget_exceeded",
                "the image is too large to decode",
            ),
            (
                InvalidHints,
                "PF-2008",
                400,
                "invalid_hints",
                "the mask hints are invalid",
            ),
            (
                ResultExpired,
                "PF-2009",
                410,
                "result_expired",
                "the result has expired",
            ),
            (
                NotFound,
                "PF-2010",
                404,
                "not_found",
                "the requested resource was not found",
            ),
            (
                Conflict,
                "PF-2011",
                409,
                "conflict",
                "the request conflicts with the current state",
            ),
            (
                PlanHasSubscriptions,
                "PF-2012",
                409,
                "plan_has_subscriptions",
                "plan has subscriptions and cannot be removed",
            ),
            (
                WebhookSignatureInvalid,
                "PF-2013",
                400,
                "webhook_signature_invalid",
                "the webhook signature could not be verified",
            ),
            (
                QuotaImagesExceeded,
                "PF-3001",
                429,
                "quota_images_exceeded",
                "image quota exceeded; upgrade your plan for more",
            ),
            (
                QuotaVideoSecondsExceeded,
                "PF-3002",
                429,
                "quota_video_seconds_exceeded",
                "video-seconds quota exceeded; upgrade your plan for more",
            ),
            (
                QuotaConcurrencyExceeded,
                "PF-3008",
                429,
                "quota_concurrency_exceeded",
                "concurrency limit reached; upgrade your plan for more",
            ),
            (
                FeatureNotEntitled,
                "PF-3003",
                403,
                "feature_not_entitled",
                "your plan does not include this feature; upgrade to use it",
            ),
            (
                RetryAttemptsExceeded,
                "PF-3004",
                409,
                "retry_attempts_exceeded",
                "the retry limit for this job was reached",
            ),
            (
                QueueFull,
                "PF-3005",
                429,
                "queue_full",
                "the system is busy; retry shortly",
            ),
            (
                StorageHeadroomExceeded,
                "PF-3006",
                429,
                "storage_headroom_exceeded",
                "storage headroom exceeded; free space or upgrade your plan",
            ),
            (
                RateLimited,
                "PF-3007",
                429,
                "rate_limited",
                "too many requests; retry after the reset window",
            ),
            (
                AttestationMissing,
                "PF-4001",
                403,
                "attestation_missing",
                "an ownership attestation is required to create this job",
            ),
            (
                QualityGateFailed,
                "PF-4002",
                422,
                "quality_gate_failed",
                "the output failed the quality gates; see the job report",
            ),
            (
                ResourceBudgetExceeded,
                "PF-4005",
                500,
                "resource_budget_exceeded",
                "the job exceeded its resource budget and was stopped",
            ),
            (
                RoundtripMismatch,
                "PF-4006",
                500,
                "roundtrip_mismatch",
                "the pipeline produced an inconsistent result; the job failed",
            ),
            (
                OutputMismatch,
                "PF-4007",
                500,
                "output_mismatch",
                "the encoded output did not match expectations",
            ),
            (
                ProvenanceStripDenied,
                "PF-4101",
                403,
                "provenance_strip_denied",
                "provenance stripping is not enabled for this request",
            ),
            (
                Internal,
                "PF-5000",
                500,
                "internal_error",
                "an internal error occurred",
            ),
            (
                DatabaseUnavailable,
                "PF-5001",
                503,
                "database_unavailable",
                "the database is temporarily unavailable",
            ),
            (
                CacheUnavailable,
                "PF-5003",
                503,
                "cache_unavailable",
                "the cache is temporarily unavailable",
            ),
            (
                InvalidStateTransition,
                "PF-5002",
                409,
                "invalid_state_transition",
                "this transition is not allowed",
            ),
            (
                NotImplemented,
                "PF-5004",
                501,
                "not_implemented",
                "this endpoint is not implemented yet",
            ),
            (
                BillingNotConfigured,
                "PF-5005",
                503,
                "billing_not_configured",
                "billing is not configured",
            ),
        ]
    }

    /// AC: the variant-to-response table test. Exact code, status, title
    /// and default detail for every variant, plus the full JSON body
    /// (type URL, status, code, title, detail) in both profiles.
    #[test]
    fn variant_to_response_table() {
        let table = response_table();
        assert_eq!(table.len(), 42, "a variant is missing from the table");
        assert_eq!(
            table.len(),
            all_variants().len(),
            "table and variant list disagree"
        );
        let mut codes: Vec<&str> = table.iter().map(|(_, c, _, _, _)| *c).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), 42, "two variants share a code");

        for (err, code, status, title, detail) in &table {
            assert_eq!(err.code(), *code, "{code}");
            assert_eq!(err.status(), *status, "{code}");
            assert_eq!(err.title(), *title, "{code}");
            assert_eq!(err.default_detail(), *detail, "{code}");
            for profile in [Profile::Development, Profile::Production] {
                let problem = err.to_problem(profile, Some("01JTABLE"), None);
                let json = problem.to_json();
                assert_eq!(
                    json["type"],
                    format!("https://docs.pureframe.dev/errors/{code}"),
                    "{code}"
                );
                assert_eq!(json["title"], *title, "{code}");
                assert_eq!(json["status"], *status, "{code}");
                assert_eq!(json["code"], *code, "{code}");
                assert_eq!(json["detail"], *detail, "{code}");
                assert_eq!(json["request_id"], "01JTABLE", "{code}");
            }
        }
    }

    /// Debug vs prod body shape, same error + same caller detail: the
    /// two bodies agree on everything except `detail` — dev shows the
    /// caller text, prod shows the safe default and no trace of it.
    #[test]
    fn debug_vs_prod_body_shape() {
        let caller = "sql: connection refused at 10.0.0.4:5432 (password=SECRET)";
        let dev = AppError::DatabaseUnavailable.to_problem(
            Profile::Development,
            Some("01JDEBUGVSPROD"),
            Some(caller),
        );
        let prod = AppError::DatabaseUnavailable.to_problem(
            Profile::Production,
            Some("01JDEBUGVSPROD"),
            Some(caller),
        );
        assert_eq!(dev.code, prod.code);
        assert_eq!(dev.status, prod.status);
        assert_eq!(dev.title, prod.title);
        assert_eq!(dev.problem_type, prod.problem_type);
        assert_eq!(dev.request_id, prod.request_id);
        assert_eq!(dev.detail, caller);
        assert_eq!(prod.detail, "the database is temporarily unavailable");
        assert!(!prod.detail.contains("10.0.0.4"), "leaked: {}", prod.detail);
        assert!(!prod.detail.contains("SECRET"), "leaked: {}", prod.detail);
        assert_ne!(dev.detail, prod.detail);
        // JSON level: same keys, different detail value.
        let dev_json = dev.to_json();
        let prod_json = prod.to_json();
        assert_eq!(dev_json["code"], prod_json["code"]);
        assert_eq!(dev_json["detail"], caller);
        assert_eq!(
            prod_json["detail"],
            "the database is temporarily unavailable"
        );
    }

    /// The Phase 0 stub code (P0-064): PF-5004, 501, and the
    /// problem body carries it with the static detail.
    #[test]
    fn not_implemented_mapping() {
        let err = AppError::NotImplemented;
        assert_eq!(err.code(), "PF-5004");
        assert_eq!(err.status(), 501);
        assert_eq!(err.title(), "not_implemented");
        assert_eq!(err.default_detail(), "this endpoint is not implemented yet");
        let problem = err.to_problem(Profile::Production, Some("01JREQID123"), None);
        assert_eq!(problem.code, "PF-5004");
        assert_eq!(problem.status, 501);
    }

    /// Request-id propagation into bodies: present in dev and prod when
    /// known, omitted from the JSON entirely when unknown.
    #[test]
    fn request_id_propagates_into_bodies() {
        for profile in [Profile::Development, Profile::Production] {
            let with_id = AppError::NotFound.to_problem(profile, Some("01JREQID123"), None);
            assert_eq!(with_id.request_id.as_deref(), Some("01JREQID123"));
            assert_eq!(with_id.to_json()["request_id"], "01JREQID123");

            let without_id = AppError::NotFound.to_problem(profile, None, None);
            assert!(without_id.request_id.is_none());
            assert!(without_id.to_json().get("request_id").is_none());
        }
    }
}
