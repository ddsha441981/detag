//! Live test for the stage-event writer + mask-snapshot reader
//! (P2-018, ADR-0086, FR-J-04).
//!
//! Applies ONLY the 001 + 002 migration pairs plus the P1-005
//! profile-fields migration plus the P1-021 revoked-before
//! migration plus the 004 audit-flags-misc migration plus the
//! P1-038 jobs-key-id migration plus the P1-095 aup-version
//! migration (copied from the repo's real `migrations/` into a
//! scratch dir — the same pattern as `job_events_retry.rs`) to a
//! scratch DATABASE (`detag_p018_snap` / `detag_p018_fk`, created
//! and dropped by the test) — never the dev database. Creates a
//! user + job through the repos, records mask-snapshot stage
//! events, reads them back, and asserts the payload round-trips
//! and the reader filters other events out; also asserts the FK:
//! recording for a job id with no jobs row fails with
//! `ForeignKeyViolation` (the caller treats that as best-effort,
//! never failing the job).
//!
//! The payload is built by hand here (core cannot depend on the
//! engine's `MaskSnapshot` type) and mirrors its JSON shape
//! exactly: `event = 'mask_snapshot'`, stage
//! `detect | detect_refine`, `space = 'decoded'`, nested
//! `mask` RegionSet.

use detag_core::db::{connect, DbPool, PoolConfig};
use detag_core::migrate::{migrate_revert_last, migrate_up};
use detag_core::repos::job_events::{
    delay_ms, mask_snapshot_events_for_job, record_retry_event, record_stage_event,
    retry_events_for_job, RetryEventRow,
};
use detag_core::repos::jobs::{create as create_job, NewJob};
use detag_core::repos::users::create as create_user;
use detag_core::repos::RepoError;
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;

const TEST_DB_SNAP: &str = "detag_p018_snap";
const TEST_DB_FILTER: &str = "detag_p018_filter";
const TEST_DB_FK: &str = "detag_p018_fk";

fn database_url() -> String {
    std::env::var("PF_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://pf:pf@localhost:5432/pf".to_string())
}

fn test_database_url(db: &str) -> String {
    let mut url = url::Url::parse(&database_url()).expect("PF_DATABASE_URL parses");
    url.set_path(&format!("/{db}"));
    url.to_string()
}

fn repo_migrations_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("migrations")
}

/// A scratch dir holding ONLY the 001 + 002 pairs + the P1-005
/// profile-fields pair + the P1-021 revoked-before pair + the
/// 004 audit-flags-misc pair + the P1-038 jobs-key-id pair +
/// the P1-095 aup-version pair (same set as `job_events_retry.rs`
/// — 002 depends on 001's users table; the jobs repo writes
/// `key_id` since P1-038; the users repo INSERTs + RETURNs
/// `aup_version` since P1-095). One dir per test (the tests in
/// this file run in parallel).
fn migrations_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "detag-p018-migrations-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch migrations dir");
    let repo = repo_migrations_dir();
    for stem in [
        "20261112064220_users_sessions",
        "20261112064924_jobs_artifacts",
        "20261112065339_audit_flags_misc",
        "20261113040605_user_profile_fields",
        "20261113120835_users_revoked_before",
        "20261114180600_jobs_key_id",
        "20261121182606_users_aup_version",
    ] {
        for ext in ["up.sql", "down.sql"] {
            let name = format!("{stem}.{ext}");
            std::fs::copy(repo.join(&name), dir.join(&name)).expect("copy migration pair");
        }
    }
    dir
}

async fn scratch_pool(db: &str, tag: &str) -> (DbPool, PathBuf) {
    // Create the scratch database (drop a stale one first — a
    // previous interrupted run may have left it behind). The
    // names are static literals (the sqlx 0.9 dynamic-SQL lint
    // forbids format! here) — one literal per test db.
    let admin = connect(&database_url(), &PoolConfig::default())
        .await
        .expect("connect to dev db");
    let (drop_sql, create_sql): (&str, &str) = match db {
        TEST_DB_SNAP => (
            "DROP DATABASE IF EXISTS \"detag_p018_snap\"",
            "CREATE DATABASE \"detag_p018_snap\"",
        ),
        TEST_DB_FILTER => (
            "DROP DATABASE IF EXISTS \"detag_p018_filter\"",
            "CREATE DATABASE \"detag_p018_filter\"",
        ),
        TEST_DB_FK => (
            "DROP DATABASE IF EXISTS \"detag_p018_fk\"",
            "CREATE DATABASE \"detag_p018_fk\"",
        ),
        _ => panic!("unknown scratch db {db}"),
    };
    sqlx::query(drop_sql)
        .execute(&admin)
        .await
        .expect("drop stale scratch db");
    sqlx::query(create_sql)
        .execute(&admin)
        .await
        .expect("create scratch db");
    admin.close().await;
    let pool = connect(&test_database_url(db), &PoolConfig::default())
        .await
        .expect("connect to scratch db");
    let dir = migrations_dir(tag);
    migrate_up(&pool, &dir).await.expect("migrate up");
    (pool, dir)
}

async fn drop_scratch_db(pool: &DbPool, db: &str, dir: &PathBuf) {
    // Revert the last applied migration (now the P1-095
    // aup-version one), then drop the db.
    let _ = migrate_revert_last(pool, dir).await;
    pool.close().await;
    let admin = connect(&database_url(), &PoolConfig::default())
        .await
        .expect("connect to dev db");
    let drop_sql: &str = match db {
        TEST_DB_SNAP => "DROP DATABASE IF EXISTS \"detag_p018_snap\"",
        TEST_DB_FILTER => "DROP DATABASE IF EXISTS \"detag_p018_filter\"",
        TEST_DB_FK => "DROP DATABASE IF EXISTS \"detag_p018_fk\"",
        _ => panic!("unknown scratch db {db}"),
    };
    sqlx::query(drop_sql)
        .execute(&admin)
        .await
        .expect("drop scratch db");
    admin.close().await;
    let _ = std::fs::remove_dir_all(dir);
}

async fn seed_job(pool: &DbPool) -> Uuid {
    let user = create_user(pool, "p018@example.com", "hash-placeholder")
        .await
        .expect("create user");
    let job = create_job(
        pool,
        &NewJob {
            user_id: user.id,
            upload_id: None,
            kind: "image",
            mode: "full",
            status: "queued",
            lane: "free",
            params: serde_json::json!({}),
            idempotency_key: None,
            key_id: None,
        },
    )
    .await
    .expect("create job");
    job.id
}

/// A mask-snapshot payload in the engine `MaskSnapshot` shape
/// (one box region, decoded space) — hand-built because core
/// cannot depend on the engine type.
fn snapshot_payload(stage: &str) -> serde_json::Value {
    serde_json::json!({
        "event": "mask_snapshot",
        "stage": stage,
        "space": "decoded",
        "mask": {
            "schema_version": 1,
            "image_width": 800,
            "image_height": 600,
            "regions": [{
                "shape": {"type": "box", "x": 10, "y": 20, "width": 100, "height": 50},
                "kind": "template",
                "confidence": 0.9,
                "source_model": "template-pack v3"
            }]
        }
    })
}

#[tokio::test]
async fn mask_snapshot_stage_event_round_trips() {
    let (pool, dir) = scratch_pool(TEST_DB_SNAP, "snap").await;
    let job_id = seed_job(&pool).await;
    let payload = snapshot_payload("detect");
    let id = record_stage_event(&pool, job_id, &payload)
        .await
        .expect("record stage event");
    assert_ne!(id, Uuid::nil(), "the event row gets an id");
    let events = mask_snapshot_events_for_job(&pool, job_id)
        .await
        .expect("read mask snapshots");
    assert_eq!(events.len(), 1, "exactly one mask snapshot");
    assert_eq!(events[0], payload, "the payload round-trips byte-for-byte");
    assert_eq!(events[0]["event"], "mask_snapshot");
    assert_eq!(events[0]["stage"], "detect");
    assert_eq!(events[0]["space"], "decoded");
    assert_eq!(events[0]["mask"]["schema_version"], 1);
    drop_scratch_db(&pool, TEST_DB_SNAP, &dir).await;
}

#[tokio::test]
async fn mask_snapshot_reader_filters_other_events() {
    let (pool, dir) = scratch_pool(TEST_DB_FILTER, "filter").await;
    let job_id = seed_job(&pool).await;
    // A mask snapshot at each stage, plus noise: a stage event
    // with a different event tag and a retry state_change event —
    // the reader must return only the two snapshots, in order.
    record_stage_event(&pool, job_id, &snapshot_payload("detect"))
        .await
        .expect("record detect snapshot");
    record_stage_event(
        &pool,
        job_id,
        &serde_json::json!({"event": "progress_note", "stage": "detect", "percent": 0.5}),
    )
    .await
    .expect("record other stage event");
    record_retry_event(
        &pool,
        job_id,
        &RetryEventRow {
            attempt: 0,
            delay_ms: delay_ms(Duration::from_secs(60)),
            error: "boom".to_string(),
        },
    )
    .await
    .expect("record retry event");
    record_stage_event(&pool, job_id, &snapshot_payload("detect_refine"))
        .await
        .expect("record detect_refine snapshot");
    let events = mask_snapshot_events_for_job(&pool, job_id)
        .await
        .expect("read mask snapshots");
    assert_eq!(events.len(), 2, "only the two snapshots");
    assert_eq!(events[0]["stage"], "detect");
    assert_eq!(events[1]["stage"], "detect_refine");
    // The noise rows are still there, just not returned here.
    let retries = retry_events_for_job(&pool, job_id)
        .await
        .expect("read retry events");
    assert_eq!(retries.len(), 1, "the retry event is stored too");
    drop_scratch_db(&pool, TEST_DB_FILTER, &dir).await;
}

#[tokio::test]
async fn stage_event_for_unknown_job_fails_foreign_key() {
    let (pool, dir) = scratch_pool(TEST_DB_FK, "fk").await;
    let err = record_stage_event(&pool, Uuid::now_v7(), &snapshot_payload("detect"))
        .await
        .expect_err("no jobs row — the FK must fail");
    assert!(
        matches!(err, RepoError::ForeignKeyViolation { .. }),
        "expected ForeignKeyViolation, got {err:?}"
    );
    drop_scratch_db(&pool, TEST_DB_FK, &dir).await;
}
