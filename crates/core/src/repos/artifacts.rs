//! Artifacts key lookups (P0-060, E0.6). SQL lives here, not in
//! services (coding standards). `query_scalar!` macros are
//! compile-time checked against the live schema, with offline data
//! checked in under `.sqlx/` (run `just sqlx-prepare` after
//! changing a query; CI runs `just sqlx-prepare-check`).
//!
//! This repo is deliberately narrow: the GC job (detag-gc) is the
//! only caller, and it only needs storage keys — never full rows.
//! [`expired_storage_keys`] is the per-plan retention source:
//! every artifact row carries `expires_at` (now + plan TTL at
//! creation, FR-J-09), so the GC deletes exactly the keys whose
//! expiry passed, without knowing any plan. [`all_storage_keys`]
//! is the orphan detector's "known" set: a key the database
//! references — as an artifact OR as an upload's input — is not
//! an orphan. Inputs have no `expires_at`, so the GC never deletes
//! them; the ILM 3-day ceiling (ops/minio/lifecycle.json) is the
//! input backstop.

use super::error::RepoError;
use uuid::Uuid;

/// One artifact row, exactly as the row holds it. `expires_at`
/// is `created + plan TTL` (FR-J-09), computed by the caller
/// with [`crate::quality_reports::expiry_for_ttl`]; the repo
/// never knows a plan.
#[derive(Debug, Clone, PartialEq)]
pub struct Artifact {
    pub id: Uuid,
    pub job_id: Uuid,
    pub r#type: String,
    pub storage_key: String,
    pub bytes: i64,
    pub sha256: String,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

/// An artifact to persist. `expires_at` is `created + plan TTL`,
/// computed by the caller; `sha256` is the hex digest of the
/// stored bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct NewArtifact<'a> {
    pub job_id: Uuid,
    pub r#type: &'a str,
    pub storage_key: &'a str,
    pub bytes: i64,
    pub sha256: &'a str,
    pub expires_at: DateTime<Utc>,
}

/// Insert an artifact. A second artifact of the same type for
/// the same job refreshes the row instead of duplicating it
/// (retry-safe: the worker re-inserts the same three rows when
/// apalis retries a job — `ON CONFLICT (job_id, type) DO
/// UPDATE`). An unknown job fails with `ForeignKeyViolation`;
/// a type outside the CHECK (`output|mask|preview_before|
/// preview_after|report|batch_zip|detections`, P2-095) fails
/// with `CheckViolation`.
pub async fn insert(
    pool: impl sqlx::Executor<'_, Database = sqlx::Postgres>,
    artifact: &NewArtifact<'_>,
) -> Result<Artifact, RepoError> {
    sqlx::query_as!(
        Artifact,
        "INSERT INTO artifacts (job_id, type, storage_key, bytes, sha256, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (job_id, type) DO UPDATE
           SET storage_key = EXCLUDED.storage_key, bytes = EXCLUDED.bytes,
               sha256 = EXCLUDED.sha256, expires_at = EXCLUDED.expires_at
         RETURNING id, job_id, type, storage_key, bytes, sha256, expires_at, created_at",
        artifact.job_id,
        artifact.r#type,
        artifact.storage_key,
        artifact.bytes,
        artifact.sha256,
        artifact.expires_at
    )
    .fetch_one(pool)
    .await
    .map_err(RepoError::from_sqlx)
}

use chrono::{DateTime, Utc};
use sqlx::{Executor, Postgres};

/// Storage keys of artifacts whose retention expired at `now`
/// (`expires_at <= now`). One row per key.
pub async fn expired_storage_keys<'e, E>(
    executor: E,
    now: DateTime<Utc>,
) -> Result<Vec<String>, RepoError>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query_scalar!(
        "SELECT storage_key FROM artifacts WHERE expires_at <= $1",
        now
    )
    .fetch_all(executor)
    .await
    .map_err(RepoError::from_sqlx)
}

/// Every storage key the database knows about: artifact keys plus
/// upload input keys. The GC treats any of these as "known" (not
/// an orphan); anything else in the bucket is an orphan.
pub async fn all_storage_keys<'e, E>(executor: E) -> Result<Vec<String>, RepoError>
where
    E: Executor<'e, Database = Postgres>,
{
    // The `!` on the output column tells sqlx the UNION result is
    // NOT NULL: both sources are NOT NULL columns, but a UNION's
    // output is nullable in sqlx's inference without it.
    sqlx::query_scalar!(
        "SELECT storage_key AS \"storage_key!\" FROM artifacts \
         UNION SELECT storage_key FROM uploads"
    )
    .fetch_all(executor)
    .await
    .map_err(RepoError::from_sqlx)
}
