//! Live quality-report tests (P2-078, FR-Q-02).
//!
//! Exercises the `repos::quality_reports` persistence + the
//! retention rule against a real Postgres on `PF_DATABASE_URL`
//! (default: `postgres://pf:pf@localhost:5432/pf`) — a scratch
//! database per test (created and dropped by the test, the
//! `repos_live.rs` pattern — never the dev database), with all
//! migrations applied. Docker cannot start containers on this
//! VM (DOCKER-001), so these tests use the native postgres.
//! The `pf` role needs CREATEDB (granted in the VM dev setup;
//! CI's postgres service user has it).
//!
//! - `persist_and_read_back_roundtrips` — the ticket's AC: a
//!   gated report persists and reads back block-for-block.
//! - `second_report_for_same_job_is_unique_violation` — jobs
//!   1-1 quality_reports (P0-038).
//! - `unknown_job_is_foreign_key_violation` — no orphan rows.
//! - `bad_gate_is_check_violation` — only `pass`/`fail`.
//! - `purge_expired_deletes_only_expired` — retention: the GC
//!   takes exactly the rows whose `expires_at` passed.
//! - `job_delete_cascades_report` — the report dies with its job.
//! - `report_for_missing_job_is_none` — no report yet reads None.

use chrono::{DateTime, Duration, Utc};
use detag_core::db::{connect, DbPool, PoolConfig};
use detag_core::migrate::migrate_up;
use detag_core::quality_reports::expiry_for_ttl;
use detag_core::repos::error::RepoError;
use detag_core::repos::quality_reports::{self, NewQualityReport};
use detag_core::repos::{jobs, users};
use std::path::PathBuf;
use uuid::Uuid;

fn database_url() -> String {
    std::env::var("PF_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://pf:pf@localhost:5432/pf".to_string())
}

fn test_database_url(db: &str) -> String {
    let mut url = url::Url::parse(&database_url()).expect("PF_DATABASE_URL parses");
    url.set_path(&format!("/{db}"));
    url.to_string()
}

fn migrations_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("migrations")
}

/// DDL cannot take bind parameters, and sqlx 0.9 rejects
/// dynamically built SQL strings — so the DROP/CREATE statements
/// are literals selected by the (known, fixed) test DB name.
fn drop_db_sql(db: &str) -> &'static str {
    match db {
        "detag_p078_quality_reports" => "DROP DATABASE IF EXISTS detag_p078_quality_reports",
        "detag_p078_quality_reports_dup" => {
            "DROP DATABASE IF EXISTS detag_p078_quality_reports_dup"
        }
        "detag_p078_quality_reports_fk" => "DROP DATABASE IF EXISTS detag_p078_quality_reports_fk",
        "detag_p078_quality_reports_gate" => {
            "DROP DATABASE IF EXISTS detag_p078_quality_reports_gate"
        }
        "detag_p078_quality_reports_purge" => {
            "DROP DATABASE IF EXISTS detag_p078_quality_reports_purge"
        }
        "detag_p078_quality_reports_cascade" => {
            "DROP DATABASE IF EXISTS detag_p078_quality_reports_cascade"
        }
        "detag_p078_quality_reports_none" => {
            "DROP DATABASE IF EXISTS detag_p078_quality_reports_none"
        }
        _ => panic!("unknown P2-078 test db {db}"),
    }
}

fn create_db_sql(db: &str) -> &'static str {
    match db {
        "detag_p078_quality_reports" => "CREATE DATABASE detag_p078_quality_reports",
        "detag_p078_quality_reports_dup" => "CREATE DATABASE detag_p078_quality_reports_dup",
        "detag_p078_quality_reports_fk" => "CREATE DATABASE detag_p078_quality_reports_fk",
        "detag_p078_quality_reports_gate" => "CREATE DATABASE detag_p078_quality_reports_gate",
        "detag_p078_quality_reports_purge" => "CREATE DATABASE detag_p078_quality_reports_purge",
        "detag_p078_quality_reports_cascade" => {
            "CREATE DATABASE detag_p078_quality_reports_cascade"
        }
        "detag_p078_quality_reports_none" => "CREATE DATABASE detag_p078_quality_reports_none",
        _ => panic!("unknown P2-078 test db {db}"),
    }
}

async fn setup(db: &str) -> DbPool {
    let url = database_url();
    let admin = connect(&url, &PoolConfig::default())
        .await
        .unwrap_or_else(|err| {
            panic!(
                "live P2-078 test needs Postgres on {url}: {err} — start it with `just dev` (or the native postgres, see DOCKER-001)"
            )
        });
    sqlx::query(drop_db_sql(db))
        .execute(&admin)
        .await
        .expect("drop stale test db");
    sqlx::query(create_db_sql(db))
        .execute(&admin)
        .await
        .unwrap_or_else(|err| panic!("live P2-078 test needs CREATEDB for the pf role: {err}"));
    admin.close().await;

    let pool = connect(&test_database_url(db), &PoolConfig::default())
        .await
        .expect("connect to the scratch database");
    migrate_up(&pool, &migrations_dir())
        .await
        .expect("migrate up");
    pool
}

async fn teardown(pool: DbPool, db: &str) {
    pool.close().await;
    let admin = connect(&database_url(), &PoolConfig::default())
        .await
        .expect("reconnect for cleanup");
    sqlx::query(drop_db_sql(db))
        .execute(&admin)
        .await
        .expect("drop test db");
    admin.close().await;
}

/// A fresh user + queued image job to hang a report on. The
/// email is unique per call (a process-wide counter): one test
/// may build several jobs in the same scratch DB.
async fn make_job(pool: &DbPool) -> jobs::Job {
    static NEXT_USER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT_USER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let user = users::create(pool, &format!("quality-reports-{n}@example.com"), "h")
        .await
        .expect("create user");
    jobs::create(
        pool,
        &jobs::NewJob {
            user_id: user.id,
            upload_id: None,
            kind: "image",
            mode: "inpaint",
            status: "queued",
            lane: "standard",
            params: serde_json::json!({}),
            idempotency_key: None,
            key_id: None,
        },
    )
    .await
    .expect("create job")
}

/// A gated report's persisted parts (the P2-075 blocks, as the
/// engine conversion builds them), expiring `ttl_hours` after
/// `now` under `expiry_for_ttl`.
fn new_report(job_id: Uuid, ttl_hours: i64, now: DateTime<Utc>) -> NewQualityReport {
    NewQualityReport {
        job_id,
        schema_version: 1,
        engine_version: "engine-0.1.0".to_string(),
        models: serde_json::json!({"detector": "dbnet-det-v2", "inpainter": "lama-fp16-v1"}),
        metrics: serde_json::json!({"ssim_unmasked": 0.991, "psnr_unmasked_db": 41.2, "gate": "pass", "gate_reasons": []}),
        encode: serde_json::json!({"estimated_source_q": 92}),
        regions: serde_json::json!([{"id": 1, "type": "template", "confidence": 0.94, "pixels": 18234}]),
        gate: "pass".to_string(),
        retried: false,
        seed: "42".to_string(),
        expires_at: expiry_for_ttl(ttl_hours, now),
    }
}

#[tokio::test]
async fn persist_and_read_back_roundtrips() {
    let db = "detag_p078_quality_reports";
    let pool = setup(db).await;
    let job = make_job(&pool).await;
    let now = Utc::now();

    let created = quality_reports::insert(&pool, &new_report(job.id, 6, now))
        .await
        .expect("insert report");
    assert_eq!(created.job_id, job.id);
    assert_eq!(created.schema_version, 1);
    assert_eq!(created.engine_version, "engine-0.1.0");
    assert_eq!(created.gate, "pass");
    assert!(!created.retried);
    assert_eq!(created.seed.as_deref(), Some("42"));
    assert_eq!(created.models["detector"], "dbnet-det-v2");
    assert_eq!(created.metrics["gate"], "pass");
    assert_eq!(created.encode["estimated_source_q"], 92);
    assert_eq!(created.regions[0]["pixels"], 18234);
    // Retention: Free plan TTL (6 h) from the persist instant.
    assert!(created.expires_at >= now + Duration::hours(6) - Duration::seconds(5));
    assert!(created.expires_at <= now + Duration::hours(6) + Duration::seconds(5));

    let read = quality_reports::by_job_id(&pool, job.id)
        .await
        .expect("read report")
        .expect("report exists");
    assert_eq!(read, created, "read-back must equal the insert");

    teardown(pool, db).await;
}

#[tokio::test]
async fn second_report_for_same_job_is_unique_violation() {
    let db = "detag_p078_quality_reports_dup";
    let pool = setup(db).await;
    let job = make_job(&pool).await;
    let now = Utc::now();

    quality_reports::insert(&pool, &new_report(job.id, 6, now))
        .await
        .expect("first insert");
    let err = quality_reports::insert(&pool, &new_report(job.id, 6, now))
        .await
        .expect_err("second report for the same job must fail");
    assert!(
        matches!(err, RepoError::UniqueViolation { .. }),
        "expected UniqueViolation, got {err:?}"
    );

    teardown(pool, db).await;
}

#[tokio::test]
async fn unknown_job_is_foreign_key_violation() {
    let db = "detag_p078_quality_reports_fk";
    let pool = setup(db).await;

    let err = quality_reports::insert(&pool, &new_report(Uuid::nil(), 6, Utc::now()))
        .await
        .expect_err("report for an unknown job must fail");
    assert!(
        matches!(err, RepoError::ForeignKeyViolation { .. }),
        "expected ForeignKeyViolation, got {err:?}"
    );

    teardown(pool, db).await;
}

#[tokio::test]
async fn bad_gate_is_check_violation() {
    let db = "detag_p078_quality_reports_gate";
    let pool = setup(db).await;
    let job = make_job(&pool).await;
    let mut report = new_report(job.id, 6, Utc::now());
    report.gate = "maybe".to_string();

    let err = quality_reports::insert(&pool, &report)
        .await
        .expect_err("gate 'maybe' must fail");
    assert!(
        matches!(err, RepoError::CheckViolation { .. }),
        "expected CheckViolation, got {err:?}"
    );

    teardown(pool, db).await;
}

#[tokio::test]
async fn purge_expired_deletes_only_expired() {
    let db = "detag_p078_quality_reports_purge";
    let pool = setup(db).await;
    let now = Utc::now();
    let expired_job = make_job(&pool).await;
    let live_job = make_job(&pool).await;

    // Expired: a row whose expiry is already in the past.
    let mut expired = new_report(expired_job.id, 6, now);
    expired.expires_at = now - Duration::hours(1);
    quality_reports::insert(&pool, &expired)
        .await
        .expect("insert expired report");
    quality_reports::insert(&pool, &new_report(live_job.id, 6, now))
        .await
        .expect("insert live report");

    let purged = quality_reports::purge_expired(&pool, now)
        .await
        .expect("purge expired");
    assert_eq!(purged, 1, "exactly the expired row goes");
    assert!(
        quality_reports::by_job_id(&pool, expired_job.id)
            .await
            .expect("read expired job")
            .is_none(),
        "expired report is gone"
    );
    assert!(
        quality_reports::by_job_id(&pool, live_job.id)
            .await
            .expect("read live job")
            .is_some(),
        "live report survives the purge"
    );
    // A second purge is a no-op.
    assert_eq!(
        quality_reports::purge_expired(&pool, now)
            .await
            .expect("second purge"),
        0
    );

    teardown(pool, db).await;
}

#[tokio::test]
async fn job_delete_cascades_report() {
    let db = "detag_p078_quality_reports_cascade";
    let pool = setup(db).await;
    let job = make_job(&pool).await;
    quality_reports::insert(&pool, &new_report(job.id, 6, Utc::now()))
        .await
        .expect("insert report");

    sqlx::query("DELETE FROM jobs WHERE id = $1")
        .bind(job.id)
        .execute(&pool)
        .await
        .expect("delete job");
    assert!(
        quality_reports::by_job_id(&pool, job.id)
            .await
            .expect("read after cascade")
            .is_none(),
        "report dies with its job"
    );

    teardown(pool, db).await;
}

#[tokio::test]
async fn report_for_missing_job_is_none() {
    let db = "detag_p078_quality_reports_none";
    let pool = setup(db).await;

    assert!(
        quality_reports::by_job_id(&pool, Uuid::nil())
            .await
            .expect("read missing job")
            .is_none(),
        "no report yet reads None"
    );

    teardown(pool, db).await;
}
