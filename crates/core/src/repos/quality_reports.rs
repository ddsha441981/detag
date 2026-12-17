//! Quality-report persistence (P2-078, FR-Q-02). SQL lives here,
//! not in services (coding standards). `query_as!` macros are
//! compile-time checked against the live schema, with offline data
//! checked in under `.sqlx/` (run `just sqlx-prepare` after
//! changing a query; CI runs `just sqlx-prepare-check`).
//!
//! The table itself is P0-038 (jobs 1-1 quality_reports,
//! `UNIQUE(job_id)`, `gate` CHECK pass|fail, `ON DELETE CASCADE`
//! with the job); P2-078 adds `expires_at` (retention per plan
//! TTL) and `schema_version` (the P2-075 report schema the row
//! was written under). This repo is deliberately narrow: the
//! future engine facade is the only writer (it resolves the
//! job owner's plan TTL and builds the row from a gated engine
//! `QualityReport` via `to_new_report`), the report endpoint is the only reader,
//! and the GC is the only purger — the repo never knows a plan
//! (the artifacts.rs precedent: `expires_at` carries the TTL,
//! so retention needs no plan lookup at purge time).

use super::error::RepoError;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{Executor, Postgres};
use uuid::Uuid;

/// One persisted quality report, exactly as the row holds it.
/// The `models` / `metrics` / `encode` / `regions` blocks are the
/// engine report blocks serialized (P2-075 shape); the
/// input/output blocks are NOT stored — they live on the upload / job / artifact rows, and
/// the endpoint contract (ADR-0140) says so.
#[derive(Debug, Clone, PartialEq)]
pub struct QualityReportRow {
    pub id: Uuid,
    pub job_id: Uuid,
    pub schema_version: i32,
    pub engine_version: String,
    pub models: Value,
    pub metrics: Value,
    pub encode: Value,
    pub regions: Value,
    /// `'pass' | 'fail'` — the P2-076 gate verdict, denormalized
    /// from `metrics.gate` so listings can filter without
    /// parsing JSONB. Always agrees with `metrics["gate"]`
    /// (the conversion builds both from the same verdict).
    pub gate: String,
    pub retried: bool,
    /// The determinism seed as a decimal string (the data-model
    /// "seed text" — a `u64` does not fit a Postgres `bigint`
    /// at the top of its range, and text never overflows).
    pub seed: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

/// A report to persist. `expires_at` is `created + plan TTL`,
/// computed by the caller with
/// [`crate::quality_reports::expiry_for_ttl`]; `schema_version`
/// must equal the report's own schema version.
#[derive(Debug, Clone, PartialEq)]
pub struct NewQualityReport {
    pub job_id: Uuid,
    pub schema_version: i32,
    pub engine_version: String,
    pub models: Value,
    pub metrics: Value,
    pub encode: Value,
    pub regions: Value,
    pub gate: String,
    pub retried: bool,
    pub seed: String,
    pub expires_at: DateTime<Utc>,
}

/// Insert a report. A second report for the same job fails with
/// `RepoError::UniqueViolation` (the 1-1 contract); an unknown
/// job with `ForeignKeyViolation`; a gate other than
/// `pass`/`fail` with `CheckViolation`.
pub async fn insert(
    pool: impl sqlx::Executor<'_, Database = sqlx::Postgres>,
    report: &NewQualityReport,
) -> Result<QualityReportRow, RepoError> {
    sqlx::query_as!(
        QualityReportRow,
        "INSERT INTO quality_reports (job_id, schema_version, engine_version, models, metrics, encode, regions, gate, retried, seed, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
         RETURNING id, job_id, schema_version, engine_version, models, metrics, encode, regions, gate, retried, seed, expires_at, created_at",
        report.job_id,
        report.schema_version,
        report.engine_version,
        report.models,
        report.metrics,
        report.encode,
        report.regions,
        report.gate,
        report.retried,
        report.seed,
        report.expires_at
    )
    .fetch_one(pool)
    .await
    .map_err(RepoError::from_sqlx)
}

/// Fetch the report for a job. `None` when the job has no report
/// yet (job unfinished, or unknown — the caller distinguishes
/// those through the jobs table).
pub async fn by_job_id(
    pool: impl sqlx::Executor<'_, Database = sqlx::Postgres>,
    job_id: Uuid,
) -> Result<Option<QualityReportRow>, RepoError> {
    sqlx::query_as!(
        QualityReportRow,
        "SELECT id, job_id, schema_version, engine_version, models, metrics, encode, regions, gate, retried, seed, expires_at, created_at
         FROM quality_reports WHERE job_id = $1",
        job_id
    )
    .fetch_optional(pool)
    .await
    .map_err(RepoError::from_sqlx)
}

/// Delete every report whose retention expired at `now`
/// (`expires_at <= now`) and return how many rows went. The GC
/// is the only caller; a report with a future `expires_at` is
/// never touched, whatever the plan that wrote it.
pub async fn purge_expired<'e, E>(executor: E, now: DateTime<Utc>) -> Result<u64, RepoError>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query!("DELETE FROM quality_reports WHERE expires_at <= $1", now)
        .execute(executor)
        .await
        .map(|done| done.rows_affected())
        .map_err(RepoError::from_sqlx)
}
