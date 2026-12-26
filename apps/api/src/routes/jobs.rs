//! Job routes (P0-064): `/v1/jobs/*`.
//!
//! All handlers are the authenticated 501 stub
//! (`stub_authed`, P1-034) until their Phase 2/3 tickets
//! land: a caller without a credential is 401 `PF-1001`, an
//! API key without the route's scope is 403 `PF-1002`, and a
//! verified caller reaches the stub's 501. The attestation
//! route (second explicit consent step for gated provenance
//! operations) lives here because it is job-scoped.
//!
//! P1-051: `POST /v1/jobs` is the exception — the quota
//! pre-check runs before the stub. A request that names an
//! `upload_id` is gated on the plan's daily images /
//! video-seconds and the concurrency slot (429 `PF-3001` /
//! `PF-3002` / `PF-3008`, problem+json with the upgrade
//! hint, `X-Quota-*` headers on the denial); a request
//! inside quota reaches the stub's 501 with the same
//! headers. A non-empty body that is not valid JSON is 422
//! `PF-2002` (the same problem the `Json` extractor used
//! to produce).
//!
//! P1-054: every quota denial also carries the plan-matrix
//! link (`upgrade_url` = `{PF_PUBLIC_BASE_URL}/plans`) in
//! the problem body, so the client links the plan matrix
//! without hardcoding a host — and the denial creates no
//! job row, records no usage, acquires no slot, and
//! enqueues nothing (the overage policy is
//! `docs/06-DELIVERY/09-overage-policy.md`).
//!
//! P1-094: an inside-quota create also needs the ownership
//! attestation (FR-C-01): after the quota allow, the gate
//! requires the caller's attestation row for the upload —
//! without one the create is 403 `PF-4001` (problem+json,
//! with the `X-Quota-*` headers, like every job-creating
//! response). Check order is quota first, then attestation:
//! an over-quota request is denied on quota before the
//! attestation is ever consulted, so the quota tests' 429s
//! are unchanged. A request with no body, or no `upload_id`,
//! names no upload to attest for and reaches the stub
//! untouched (there is no job to reject).
//!
//! P1-052: every job-creating response carries the
//! `X-Quota-*` headers — a request with no body, or no
//! `upload_id`, reaches the stub WITH the caller's headers
//! (both probe shapes: an empty body with no content-type
//! AND an empty body with `application/json` — the matrix
//! probe sends the latter), and `POST /v1/jobs/{id}/retry`
//! carries them too (the caller's snapshot; the handler
//! reads no job row, so an unknown id still 501s — the
//! 404 ownership proof lands with the real retry handler
//! in Phase 2, ASSUMPTION-018). The numbers come from the
//! same durable snapshot as the gate and as `/v1/me`, so
//! all three agree by construction (the UI contract is
//! `docs/06-DELIVERY/08-quota-ui-contract.md`).
//!
//! P2-093 (FR-D-03): the API-layer hint rejections — hints
//! with `auto` / `metadata_only` are 400 `PF-2008` with
//! `field_errors` (ADR-0153), and hints are validated
//! against the upload's stored dims before the quota
//! pre-check. Both run before the stub; a valid request
//! is unchanged (the stub's 501 with the quota headers).
//!
//! The body is read as raw bytes on purpose: axum's
//! `Option<Json<T>>` treats an empty body as "no body"
//! only when there is no JSON content-type — an empty body
//! WITH `application/json` is a `Json` rejection (422),
//! which broke the api_key_matrix probe (the verify for
//! P1-051 went red on exactly that shape). Reading bytes
//! makes the two "no body" shapes identical, and the
//! manual parse keeps the 422 shape for genuinely malformed
//! bodies.

use super::stub_authed;
use crate::auth::AuthContext;
use crate::problem::ProblemResponse;
use crate::services::entitlements::QuotaSnapshot;
use crate::services::quota::{
    self, QuotaError, QuotaOutcome, HEADER_IMAGES_REMAINING, HEADER_VIDEO_SECONDS_REMAINING,
};
use crate::AppState;
use axum::{
    body::Bytes,
    extract::{Extension, State},
    http::HeaderValue,
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use detag_core::attestation::{self, AttestationError};
use detag_core::error::{AppError, FieldError, Profile};
use detag_core::repos::uploads;
use detag_engine::hints::{validate_hints, Hint};
use serde::Deserialize;
use uuid::Uuid;

use super::extractors::RequestId;

/// The job-create request body (P1-051): only `upload_id`
/// is read — the pre-check needs the upload to know the
/// kind and the duration. Every other spec field (mode,
/// hints, `format_policy`, `strip_metadata`, `provenance`,
/// `webhook_url`) is accepted and ignored until Phase 2
/// parses the real create body; unknown fields are ignored
/// too, so a Phase 2-shaped body already passes the gate.
///
/// P2-093: `mode` and `hints` are read for the API-layer
/// hint rejections — hints with `auto` / `metadata_only`
/// are 400 `PF-2008` with `field_errors` (ADR-0153), and
/// hints are validated against the upload's stored dims
/// before the quota pre-check (a request invalid on its
/// face never spends quota). Everything else about the
/// body is still ignored until the real create lands.
#[derive(Debug, Deserialize)]
pub struct JobCreateRequest {
    #[serde(default)]
    pub upload_id: Option<Uuid>,
    /// Jobs `mode`: `auto` / `manual` / `detect_only` /
    /// `metadata_only` (api-spec). Only `auto` and
    /// `metadata_only` matter to the hint rejections.
    #[serde(default)]
    pub mode: Option<String>,
    /// User-drawn hint regions, validated against the
    /// ORIGINAL (stored-file) dims (P2-090).
    #[serde(default)]
    pub hints: Option<Vec<Hint>>,
}

/// The API-layer mode rejections (P2-093, ADR-0153 §2/§4):
/// hints are meaningless in `metadata_only` (regions are
/// never touched) and forbidden in `auto` (detections only —
/// silently dropping user input would violate the P2-017
/// no-silent-clamp rule). The field is `hints` — the web
/// console highlights the hints editor, not the mode
/// picker. Unknown modes are not rejected here; the real
/// create handler owns mode validation.
fn mode_hint_error(mode: &str) -> Option<FieldError> {
    match mode {
        "auto" => Some(FieldError::new(
            "hints",
            "hints_not_allowed_for_mode",
            "hints are not used in auto mode",
        )),
        "metadata_only" => Some(FieldError::new(
            "hints",
            "hints_not_allowed_for_mode",
            "hints are not used in metadata_only mode",
        )),
        _ => None,
    }
}

/// 400 `PF-2008` with `field_errors` (P2-093): the hint
/// rejection the web console renders per field. Quota
/// headers ride along like every job-creating response
/// (P1-052); a snapshot failure is 500, like the gate's
/// own failure arm.
async fn invalid_hints_response(
    state: &AppState,
    user_id: Uuid,
    request_id: Option<&str>,
    errors: Vec<FieldError>,
) -> Response {
    let problem = AppError::InvalidHints
        .to_problem(Profile::Production, request_id, None)
        .with_field_errors(errors);
    let res = ProblemResponse(problem).into_response();
    match quota::snapshot_for_user(state, user_id).await {
        Ok(snapshot) => with_quota_headers(res, &snapshot),
        Err(err) => {
            tracing::error!(error = ?err, "quota snapshot failed");
            ProblemResponse(AppError::Internal.to_problem(Profile::Production, request_id, None))
                .into_response()
        }
    }
}

/// Stamp the quota headers from a snapshot onto a response:
/// today's images / video-seconds remaining (floored at 0
/// by the snapshot — never negative, even overshot).
fn with_quota_headers(mut res: Response, snapshot: &QuotaSnapshot) -> Response {
    res.headers_mut().insert(
        HEADER_IMAGES_REMAINING,
        HeaderValue::from(snapshot.daily_images.remaining as u64),
    );
    res.headers_mut().insert(
        HEADER_VIDEO_SECONDS_REMAINING,
        HeaderValue::from(snapshot.daily_video_seconds.remaining as u64),
    );
    res
}

/// The 501 stub as a response (the shared shape, rendered
/// here so the pre-check can stamp headers on it).
fn stub_response(request_id: Option<&str>) -> Response {
    ProblemResponse(AppError::NotImplemented.to_problem(Profile::Production, request_id, None))
        .into_response()
}

/// The stub's 501 with the caller's quota headers (P1-052):
/// every job-creating response carries the remaining quota,
/// gated or not. A snapshot failure is 500, like the gate's
/// own failure arm — the headers are data, not decoration.
async fn stub_with_headers(state: &AppState, user_id: Uuid, request_id: Option<&str>) -> Response {
    match quota::snapshot_for_user(state, user_id).await {
        Ok(snapshot) => with_quota_headers(stub_response(request_id), &snapshot),
        Err(err) => {
            tracing::error!(error = ?err, "quota snapshot failed");
            ProblemResponse(AppError::Internal.to_problem(Profile::Production, request_id, None))
                .into_response()
        }
    }
}

/// `POST /v1/jobs` (P1-051): the quota pre-check, then the
/// stub. Auth runs first (the extractor: no credential is
/// 401, a key without `jobs:write` is 403 — the stub's
/// guarantees are unchanged); then, when the body names an
/// upload, the pre-check decides: a denial is the 429
/// problem+json with the `X-Quota-*` headers, an allow is
/// the stub's 501 with the same headers. No body (empty, with
/// or without a JSON content-type — see the module docs for
/// why the bytes are read raw), or no `upload_id`, reaches
/// the stub WITH the caller's quota headers (P1-052 — every
/// create response carries them; there is no job to check,
/// but the caller still sees what is left). A non-empty body
/// that does not parse as JSON is 422 `PF-2002`, the same
/// problem the `Json` extractor produced.
async fn create_job(
    State(state): State<AppState>,
    Extension(id): Extension<RequestId>,
    auth: AuthContext,
    body: Bytes,
) -> Response {
    let request_id = Some(id.0.as_str());
    let Some(user) = auth.user else {
        // The extractor guarantees a user for a verified context.
        return ProblemResponse(AppError::Internal.to_problem(
            Profile::Production,
            request_id,
            None,
        ))
        .into_response();
    };
    if body.is_empty() || body.iter().all(|b| b.is_ascii_whitespace()) {
        return stub_with_headers(&state, user.id, request_id).await;
    }
    let req: JobCreateRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return ProblemResponse(AppError::ValidationFailed.to_problem(
                Profile::Production,
                request_id,
                None,
            ))
            .into_response();
        }
    };
    let hints = req.hints.unwrap_or_default();
    // P2-093: the mode rejections need no DB — a request
    // invalid on its face is rejected before quota or
    // attestation are ever consulted.
    if !hints.is_empty() {
        if let Some(mode) = req.mode.as_deref() {
            if let Some(err) = mode_hint_error(mode) {
                return invalid_hints_response(&state, user.id, request_id, vec![err]).await;
            }
        }
    }
    let Some(upload_id) = req.upload_id else {
        return stub_with_headers(&state, user.id, request_id).await;
    };
    // P2-093: validate hints against the upload's stored
    // (probed) dims before the quota pre-check. The load is
    // the same 404 as the pre-check's (missing or foreign
    // upload → `PF-2010`, no quota headers — the pre-check
    // arm below); without probed dims the check is skipped
    // (the engine still validates at prepare time, so
    // nothing is lost — a skip is never a silent accept of
    // a dims-checked failure).
    if !hints.is_empty() {
        match uploads::by_id(&state.pool, upload_id).await {
            Ok(Some(upload)) if upload.user_id == user.id => {
                if let (Some(w), Some(h)) = (upload.width, upload.height) {
                    if w > 0 && h > 0 {
                        if let Err(err) = validate_hints(&hints, w as u32, h as u32) {
                            return invalid_hints_response(
                                &state,
                                user.id,
                                request_id,
                                vec![err.field_error()],
                            )
                            .await;
                        }
                    }
                }
            }
            Ok(_) => {
                return ProblemResponse(AppError::NotFound.to_problem(
                    Profile::Production,
                    request_id,
                    None,
                ))
                .into_response();
            }
            Err(err) => {
                tracing::error!(error = ?err, "hint validation upload load failed");
                return ProblemResponse(AppError::Internal.to_problem(
                    Profile::Production,
                    request_id,
                    None,
                ))
                .into_response();
            }
        }
    }
    match quota::precheck_for_create(&state, user.id, upload_id).await {
        Ok(QuotaOutcome::Allowed(decision)) => {
            // P1-094 (FR-C-01): the attestation gate — the
            // caller's attestation row for this upload must
            // exist before a job may be created from it.
            // Without one the create is 403 PF-4001 (with the
            // quota headers, like every job-creating
            // response); with one the stub's 501 answers, as
            // before. A repo failure is a 500, like the
            // gate's own failure arm.
            match attestation::require_for_upload(&state.pool, user.id, upload_id).await {
                Ok(_) => with_quota_headers(stub_response(request_id), &decision.snapshot),
                Err(AttestationError::AttestationMissing) => {
                    let res = ProblemResponse(AppError::AttestationMissing.to_problem(
                        Profile::Production,
                        request_id,
                        None,
                    ))
                    .into_response();
                    with_quota_headers(res, &decision.snapshot)
                }
                Err(err) => {
                    tracing::error!(error = ?err, "attestation gate failed");
                    ProblemResponse(AppError::Internal.to_problem(
                        Profile::Production,
                        request_id,
                        None,
                    ))
                    .into_response()
                }
            }
        }
        Ok(QuotaOutcome::Denied(err, snapshot)) => {
            // P1-054: the denial links the plan matrix, so the
            // client can render the upgrade path without
            // hardcoding a host; no other error carries the link.
            let problem = err
                .to_problem(Profile::Production, request_id, None)
                .with_upgrade_url(quota::plans_url(&state.settings.public_base_url));
            let res = ProblemResponse(problem).into_response();
            with_quota_headers(res, &snapshot)
        }
        Err(QuotaError::UploadNotFound) => {
            ProblemResponse(AppError::NotFound.to_problem(Profile::Production, request_id, None))
                .into_response()
        }
        Err(err) => {
            tracing::error!(error = ?err, "quota pre-check failed");
            ProblemResponse(AppError::Internal.to_problem(Profile::Production, request_id, None))
                .into_response()
        }
    }
}

/// `POST /v1/jobs/{id}/retry` (P1-052): the stub, with the
/// caller's quota headers. A retry creates a new run of the
/// job, so it counts against quota (api-spec) — the caller
/// sees what is left. The handler reads NO job row: the
/// 404 ownership proof (P1-045) lands with the real retry
/// handler in Phase 2, when the handler first reads the job
/// (ASSUMPTION-018). Auth runs first (the extractor: no
/// credential is 401, a key without `jobs:write` is 403).
async fn retry_job(
    State(state): State<AppState>,
    Extension(id): Extension<RequestId>,
    auth: AuthContext,
) -> Response {
    let request_id = Some(id.0.as_str());
    let Some(user) = auth.user else {
        // The extractor guarantees a user for a verified context.
        return ProblemResponse(AppError::Internal.to_problem(
            Profile::Production,
            request_id,
            None,
        ))
        .into_response();
    };
    stub_with_headers(&state, user.id, request_id).await
}

/// The jobs nest: create, list, get, cancel, retry, SSE events,
/// result, report, attestation.
pub fn router() -> Router<AppState> {
    Router::new().nest(
        "/v1/jobs",
        Router::new()
            .route("/", post(create_job).get(stub_authed))
            .route("/{id}", get(stub_authed))
            .route("/{id}/cancel", post(stub_authed))
            .route("/{id}/retry", post(retry_job))
            .route("/{id}/events", get(stub_authed))
            .route("/{id}/result", get(stub_authed))
            .route("/{id}/report", get(stub_authed))
            .route("/{id}/attestation", post(stub_authed)),
    )
}
