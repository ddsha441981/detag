//! Pipeline handler (P2-095, FR-D-04): the `pipeline` job kind,
//! mode `detect_only`, kind `image`, end to end via the worker.
//!
//! The envelope payload is a [`PipelinePayload`]: the upload to
//! read, the mode to run, and the optional user hints. The
//! handler loads the job row, runs the engine's `detect_only`
//! (intake → detect → plan, no inpaint stage) in a blocking
//! thread, and writes three artifacts — `mask.png`,
//! `detections.json` and a minimal `report.json` — plus the
//! artifact rows, then marks the job `succeeded`.
//!
//! Failure semantics (ADR-0156 §6): a deterministic failure —
//! bad payload, wrong kind/mode, a held job, an upload that is
//! not `ready`, missing upload bytes, an engine error — fails
//! the job (status `failed` + the error document) and acks, so
//! apalis never retries work that cannot succeed. A transient
//! failure — a storage or database error — propagates as `Err`,
//! so apalis retries it under the P0-077 policy. Artifact
//! writes are retry-safe: `artifacts::insert` refreshes the
//! (job_id, type) row on conflict instead of duplicating it.
//!
//! Without services in the context the handler stays the
//! Phase-0 stub (it logs and acks) — unit-test contexts build
//! no services; production always has them. The reconciliation
//! handler follows the same pattern.

use crate::envelope::JobEnvelope;
use crate::workers::{WorkerContext, WorkerServices};
use apalis::prelude::*;
use chrono::{DateTime, Utc};
use detag_core::plans::Entitlements;
use detag_core::quality_reports::expiry_for_ttl;
use detag_core::repos::{artifacts, job_events, jobs, plans, subscriptions, uploads};
use detag_core::repos::{jobs::Job, RepoError};
use detag_engine::hints::Hint;
use detag_engine::merge::MergeMode;
use detag_engine::pipeline::{EngineError, EngineParams};
use detag_engine::report::ENGINE_VERSION;
use detag_storage::keys::{storage_key, ArtifactKind};
use detag_storage::provider::{StorageError, StorageProvider};
use image::ImageFormat;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

/// The `pipeline` payload (P2-095): which upload to run, in
/// which mode, with which hints. Unknown fields are rejected —
/// a producer that sends a field this build does not know is a
/// bug, not a payload to run half-understood. `mode` is a plain
/// string (not an enum) so an unknown mode reaches the handler
/// and fails the job closed instead of failing at the codec.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelinePayload {
    /// The upload row to read the input bytes from.
    pub upload_id: Uuid,
    /// The pipeline mode — this ticket wires `detect_only` only.
    pub mode: String,
    /// User hint regions in ORIGINAL (stored-file) space
    /// (P2-092, FR-D-03). Present → merge mode `Union`,
    /// absent → `Auto` (ADR-0153 dry-run parity).
    #[serde(default)]
    pub hints: Option<Vec<Hint>>,
}

/// The minimal `report.json` (ADR-0156 §5): a small job-level
/// document, not the engine's full `Report` and not a
/// `quality_reports` row (a gate pass|fail is meaningless with
/// no QC stage). Stored as the job's `report` artifact.
#[derive(Debug, Clone, Serialize)]
pub struct DetectOnlyReport {
    /// The job this report belongs to.
    pub job_id: Uuid,
    /// Always `"detect_only"` here.
    pub mode: &'static str,
    /// The engine that produced the detections.
    pub engine_version: &'static str,
    /// The input, as the engine saw it.
    pub input: ReportInput,
    /// The detection document (`detections.json` content).
    pub detections: serde_json::Value,
    /// SHA-256 (hex) of the `mask.png` bytes.
    pub mask_sha256: String,
    /// Wall-clock timings for the run.
    pub timings: ReportTimings,
}

/// The input line of the minimal report.
#[derive(Debug, Clone, Serialize)]
pub struct ReportInput {
    /// The upload's MIME type (e.g. `image/png`).
    pub format: String,
    /// Decoded-image width in pixels.
    pub width: u32,
    /// Decoded-image height in pixels.
    pub height: u32,
}

/// The timings line of the minimal report: the whole
/// `detect_only` call, wall-clock. The engine's per-stage
/// timings live inside `detections.timings`.
#[derive(Debug, Clone, Serialize)]
pub struct ReportTimings {
    /// The `detect_only` call, wall-clock, in milliseconds.
    pub total_ms: u64,
}

/// Run one `pipeline` envelope. Without services this is the
/// Phase-0 stub; with services it is the real `detect_only`
/// handler (or the fail-closed path for anything else).
pub async fn handle_pipeline(envelope: &JobEnvelope, ctx: &WorkerContext) -> Result<(), Error> {
    let Some(services) = ctx.services.as_deref() else {
        tracing::info!(
            job_id = %envelope.job_id,
            queue = ctx.queue,
            "pipeline handled (stub — no services in this context)"
        );
        return Ok(());
    };
    run_pipeline(envelope, ctx, services).await
}

/// A deterministic failure: the job fails and the envelope acks.
/// Carries the error document written to the job row.
struct DeterministicFailure {
    code: &'static str,
    message: String,
}

impl DeterministicFailure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Everything the handler needs, resolved once per envelope.
struct RunContext<'a> {
    services: &'a WorkerServices,
    job: Job,
    payload: PipelinePayload,
}

async fn run_pipeline(
    envelope: &JobEnvelope,
    ctx: &WorkerContext,
    services: &WorkerServices,
) -> Result<(), Error> {
    // The payload parses first: a malformed payload cannot run,
    // and the job row (if it exists) records why it failed.
    let payload: PipelinePayload = match serde_json::from_value(envelope.payload.clone()) {
        Ok(payload) => payload,
        Err(err) => {
            return fail_closed(
                services,
                envelope.job_id,
                &DeterministicFailure::new(
                    "invalid_payload",
                    format!("bad pipeline payload: {err}"),
                ),
                ctx,
            )
            .await;
        }
    };
    let run = RunContext {
        services,
        job: match load_job(services, envelope.job_id).await? {
            Some(job) => job,
            None => {
                // No job row: nothing to fail, nothing to retry —
                // the row was deleted, or the envelope is stale.
                tracing::error!(
                    job_id = %envelope.job_id,
                    queue = ctx.queue,
                    "pipeline job row missing — acking without running"
                );
                return Ok(());
            }
        },
        payload,
    };
    // A terminal job re-delivered by apalis acks without
    // re-running: the work is done, the artifacts exist.
    if run.job.status == "succeeded" || run.job.status == "failed" {
        tracing::info!(
            job_id = %envelope.job_id,
            queue = ctx.queue,
            status = %run.job.status,
            "pipeline job already terminal — acking without re-running"
        );
        return Ok(());
    }
    // A held job never starts (P1-008): a suspended user's job
    // waits for the restore to release it.
    if run.job.status == "held" {
        tracing::info!(
            job_id = %envelope.job_id,
            queue = ctx.queue,
            "pipeline job held — acking without starting"
        );
        return Ok(());
    }
    match run_detect_only(&run, ctx).await {
        Ok(()) => Ok(()),
        Err(PipelineOutcome::Deterministic(failure)) => {
            fail_job(services, run.job.id, &failure, ctx).await
        }
        Err(PipelineOutcome::Transient(err)) => Err(err),
    }
}

/// The two ways a run can fail: deterministic (fail the job,
/// ack) or transient (propagate so apalis retries).
enum PipelineOutcome {
    Deterministic(DeterministicFailure),
    Transient(Error),
}

impl From<RepoError> for PipelineOutcome {
    fn from(err: RepoError) -> Self {
        PipelineOutcome::Transient(Error::Failed(Arc::new(Box::new(err) as BoxDynError)))
    }
}

impl From<StorageError> for PipelineOutcome {
    fn from(err: StorageError) -> Self {
        // A missing object is deterministic (the bytes are gone,
        // retrying cannot bring them back); any other storage
        // failure is transient (network, auth, 5xx).
        match err {
            StorageError::NotFound { .. } => PipelineOutcome::Deterministic(
                DeterministicFailure::new("upload_missing", err.to_string()),
            ),
            _ => PipelineOutcome::Transient(Error::Failed(Arc::new(Box::new(err) as BoxDynError))),
        }
    }
}

async fn load_job(services: &WorkerServices, job_id: Uuid) -> Result<Option<Job>, Error> {
    // A missing row is Ok(None) in this codebase; any DB error
    // is transient, so it propagates for an apalis retry.
    jobs::by_id(&services.pool, job_id)
        .await
        .map_err(|err| Error::Failed(Arc::new(Box::new(err) as BoxDynError)))
}

async fn run_detect_only(run: &RunContext<'_>, ctx: &WorkerContext) -> Result<(), PipelineOutcome> {
    let services = run.services;
    let job = &run.job;
    // The mode and kind gate: this ticket wires `detect_only`
    // for image jobs only. Anything else fails closed — never
    // stub-acked, never run as the wrong mode.
    if run.payload.mode != "detect_only" {
        return Err(PipelineOutcome::Deterministic(DeterministicFailure::new(
            "unsupported_mode",
            format!("pipeline mode '{}' is not wired", run.payload.mode),
        )));
    }
    if job.kind != "image" {
        return Err(PipelineOutcome::Deterministic(DeterministicFailure::new(
            "unsupported_kind",
            format!("detect_only runs image jobs, got kind '{}'", job.kind),
        )));
    }
    if job.upload_id != Some(run.payload.upload_id) {
        return Err(PipelineOutcome::Deterministic(DeterministicFailure::new(
            "upload_mismatch",
            "payload upload_id does not match the job's upload",
        )));
    }
    let upload = uploads::by_id(&services.pool, run.payload.upload_id)
        .await
        .map_err(PipelineOutcome::from)?
        .ok_or_else(|| {
            PipelineOutcome::Deterministic(DeterministicFailure::new(
                "upload_missing",
                "upload row not found",
            ))
        })?;
    if upload.status != "ready" {
        return Err(PipelineOutcome::Deterministic(DeterministicFailure::new(
            "upload_not_ready",
            format!("upload status '{}' is not ready", upload.status),
        )));
    }
    // Size guard (ADR-0156 §2): fail fast on an upload over the
    // intake cap instead of fetching bytes the engine would
    // refuse — the intake enforces the same cap after decode.
    if upload.bytes as u64 > EngineParams::default().max_bytes {
        return Err(PipelineOutcome::Deterministic(DeterministicFailure::new(
            "upload_too_large",
            format!(
                "upload is {} bytes, over the {}-byte intake cap",
                upload.bytes,
                EngineParams::default().max_bytes
            ),
        )));
    }
    // The owner's plan sets the artifact TTL (Free 6 h / Pro
    // 24 h / Business 72 h): the active subscription's plan,
    // else the Free plan. A missing plan fails the job — the
    // catalog is seeded by migration, so a missing Free plan
    // means the database is broken, not the job.
    let ttl_hours = resolve_ttl_hours(services, job.user_id).await?;
    let expires_at = expiry_for_ttl(ttl_hours, Utc::now());
    jobs::mark_started(&services.pool, job.id, "detect")
        .await
        .map_err(PipelineOutcome::from)?;
    record_stage(services, job.id, "detect").await?;
    let input = services
        .storage
        .get_bytes(&upload.storage_key)
        .await
        .map_err(PipelineOutcome::from)?;
    let params = EngineParams {
        mode: if run.payload.hints.as_ref().is_some_and(|h| !h.is_empty()) {
            MergeMode::Union
        } else {
            MergeMode::Auto
        },
        hints: run.payload.hints.clone().unwrap_or_default(),
        ..EngineParams::default()
    };
    // The engine is synchronous and CPU-bound: run it off the
    // async runtime so a big image never stalls the queues.
    let engine = Arc::clone(&services.engine);
    let started = Instant::now();
    let output = tokio::task::spawn_blocking(move || engine.detect_only(&input, &params))
        .await
        .map_err(|err| {
            PipelineOutcome::Transient(Error::Failed(Arc::new(Box::new(err) as BoxDynError)))
        })?
        .map_err(|err: EngineError| {
            PipelineOutcome::Deterministic(DeterministicFailure::new(
                err.pf_code().unwrap_or("engine_error"),
                err.to_string(),
            ))
        })?;
    let total_ms = started.elapsed().as_millis() as u64;
    // The mask as PNG bytes (the CLI writes the same image to a
    // file; here it goes to storage), the detections as JSON,
    // and the minimal report that ties them to the job.
    let mut mask_buf = Vec::new();
    image::DynamicImage::ImageLuma8(output.mask)
        .write_to(&mut Cursor::new(&mut mask_buf), ImageFormat::Png)
        .map_err(|err| {
            PipelineOutcome::Deterministic(DeterministicFailure::new(
                "mask_encode_failed",
                format!("mask PNG encode failed: {err}"),
            ))
        })?;
    let mask_sha256 = hex::encode(Sha256::digest(&mask_buf));
    let detections_json = output.detections.to_json();
    let report = DetectOnlyReport {
        job_id: job.id,
        mode: "detect_only",
        engine_version: ENGINE_VERSION,
        input: ReportInput {
            format: upload.mime.clone(),
            width: output.detections.image_width,
            height: output.detections.image_height,
        },
        detections: serde_json::from_str(&detections_json).expect("DetectionResult JSON parses"),
        mask_sha256: mask_sha256.clone(),
        timings: ReportTimings { total_ms },
    };
    let report_json = serde_json::to_string(&report).expect("DetectOnlyReport is serializable");
    let now = services.clock.now();
    let date = now.date_naive();
    let env = &services.storage_env;
    write_artifact(
        services,
        job.id,
        "mask",
        ArtifactKind::Mask,
        &mask_buf,
        "image/png",
        &mask_sha256,
        expires_at,
        env,
        date,
    )
    .await?;
    let detections_sha = hex::encode(Sha256::digest(detections_json.as_bytes()));
    write_artifact(
        services,
        job.id,
        "detections",
        ArtifactKind::Detections,
        detections_json.as_bytes(),
        "application/json",
        &detections_sha,
        expires_at,
        env,
        date,
    )
    .await?;
    let report_sha = hex::encode(Sha256::digest(report_json.as_bytes()));
    write_artifact(
        services,
        job.id,
        "report",
        ArtifactKind::Report,
        report_json.as_bytes(),
        "application/json",
        &report_sha,
        expires_at,
        env,
        date,
    )
    .await?;
    jobs::mark_finished(&services.pool, job.id, "succeeded", 1.0, None)
        .await
        .map_err(PipelineOutcome::from)?;
    record_stage(services, job.id, "done").await?;
    tracing::info!(
        job_id = %job.id,
        queue = ctx.queue,
        total_ms,
        detections = output.detections.regions.len(),
        "detect_only pipeline succeeded"
    );
    Ok(())
}

/// Write one artifact's bytes to storage and its row to the DB.
/// A retry re-writes the same bytes and refreshes the same row
/// (`ON CONFLICT (job_id, type) DO UPDATE`), so a partially
/// written job never duplicates artifacts.
#[allow(clippy::too_many_arguments)]
async fn write_artifact(
    services: &WorkerServices,
    job_id: Uuid,
    r#type: &'static str,
    kind: ArtifactKind,
    bytes: &[u8],
    content_type: &str,
    sha256: &str,
    expires_at: DateTime<Utc>,
    env: &str,
    date: chrono::NaiveDate,
) -> Result<(), PipelineOutcome> {
    let key = storage_key(env, date, &job_id, kind, kind.fixed_ext().unwrap_or("bin"))
        .map_err(PipelineOutcome::from)?;
    services
        .storage
        .put_bytes(&key, bytes.to_vec(), content_type)
        .await
        .map_err(PipelineOutcome::from)?;
    artifacts::insert(
        &services.pool,
        &artifacts::NewArtifact {
            job_id,
            r#type,
            storage_key: &key,
            bytes: bytes.len() as i64,
            sha256,
            expires_at,
        },
    )
    .await
    .map_err(PipelineOutcome::from)?;
    Ok(())
}

/// The owner's artifact TTL in hours: the active
/// subscription's plan, else the Free plan.
async fn resolve_ttl_hours(
    services: &WorkerServices,
    user_id: Uuid,
) -> Result<i64, PipelineOutcome> {
    let plan = match subscriptions::active_for_user(&services.pool, user_id)
        .await
        .map_err(PipelineOutcome::from)?
    {
        Some(sub) => plans::by_id(&services.pool, sub.plan_id)
            .await
            .map_err(PipelineOutcome::from)?,
        None => None,
    };
    let plan = match plan {
        Some(plan) => Some(plan),
        None => plans::by_code(&services.pool, "free")
            .await
            .map_err(PipelineOutcome::from)?,
    };
    let plan = plan.ok_or_else(|| {
        PipelineOutcome::Deterministic(DeterministicFailure::new(
            "plan_missing",
            "no plan found for the job owner (not even Free)",
        ))
    })?;
    Ok(Entitlements::from_value(&plan.entitlements).result_ttl_hours)
}

/// Append a stage event for the job. A failure to record the
/// event is transient (the run's bookkeeping is part of the
/// run, so a failed event retries the run).
async fn record_stage(
    services: &WorkerServices,
    job_id: Uuid,
    stage: &str,
) -> Result<(), PipelineOutcome> {
    job_events::record_stage_event(&services.pool, job_id, &serde_json::json!({"stage": stage}))
        .await
        .map_err(PipelineOutcome::from)?;
    Ok(())
}

/// Fail the job with the deterministic error document and ack.
/// Used when the payload itself is bad (no job row to load) as
/// well as when a loaded run fails deterministically — the two
/// paths share the "fail + ack" outcome, never a retry.
async fn fail_closed(
    services: &WorkerServices,
    job_id: Uuid,
    failure: &DeterministicFailure,
    ctx: &WorkerContext,
) -> Result<(), Error> {
    match jobs::by_id(&services.pool, job_id).await {
        Ok(Some(job)) => {
            if job.status == "succeeded" || job.status == "failed" {
                tracing::info!(
                    job_id = %job_id,
                    queue = ctx.queue,
                    status = %job.status,
                    "pipeline job already terminal — acking without re-failing"
                );
                return Ok(());
            }
            fail_job(services, job_id, failure, ctx).await
        }
        Ok(None) => {
            tracing::error!(
                job_id = %job_id,
                queue = ctx.queue,
                code = failure.code,
                "pipeline payload invalid and no job row to fail — acking"
            );
            Ok(())
        }
        Err(err) => Err(Error::Failed(Arc::new(Box::new(err) as BoxDynError))),
    }
}

/// Mark the job `failed` with the error document, record the
/// `failed` stage event, and ack (return `Ok`).
async fn fail_job(
    services: &WorkerServices,
    job_id: Uuid,
    failure: &DeterministicFailure,
    ctx: &WorkerContext,
) -> Result<(), Error> {
    let error = serde_json::json!({"code": failure.code, "message": failure.message});
    jobs::mark_finished(&services.pool, job_id, "failed", 0.0, Some(error))
        .await
        .map_err(|err| Error::Failed(Arc::new(Box::new(err) as BoxDynError)))?;
    job_events::record_stage_event(
        &services.pool,
        job_id,
        &serde_json::json!({"stage": "failed", "code": failure.code}),
    )
    .await
    .map_err(|err| Error::Failed(Arc::new(Box::new(err) as BoxDynError)))?;
    tracing::error!(
        job_id = %job_id,
        queue = ctx.queue,
        code = failure.code,
        "pipeline job failed (deterministic)"
    );
    Ok(())
}
