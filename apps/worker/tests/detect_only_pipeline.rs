//! P2-095: the `detect_only` pipeline end to end, through the
//! real registry dispatch.
//!
//! Seeds a user, a `ready` upload (bytes in the memory fake),
//! and a queued `detect_only` job on a scratch Postgres DB
//! (testkit `TestCtx`, migrated), dispatches the `pipeline`
//! envelope with services (memory storage plus the real
//! `DefaultEngine` on the pinned `templates/prod` pack), and
//! asserts the job succeeds with its three artifacts: the
//! mask decodes at the fixture dims, the detections carry the
//! badge, and the minimal report ties them to the job. It also
//! covers the fail-closed paths: garbage input, an unknown
//! mode, and a terminal-job redelivery that writes nothing
//! twice.
//!
//! The badge fixture is the engine suite's own
//! (`crates/engine/tests/fixtures/detect-eval/
//! badge-ai-generated-flat-light-corner.png`, 800x450, badge
//! box 312,322,480x120 — the same fixture `pipeline.rs` in the
//! engine crate asserts against).

use chrono::{Duration, Utc};
use detag_core::clock::SystemClock;
use detag_core::metrics::Metrics;
use detag_core::reconciliation::ReconcileConfig;
use detag_core::redis::{create_pool, RedisPoolConfig};
use detag_core::repos::{jobs, uploads, users};
use detag_core::repos::{jobs::NewJob, uploads::NewUpload};
use detag_engine::detect::PositionPriors;
use detag_engine::pipeline::DefaultEngine;
use detag_engine::template_pack::TemplatePack;
use detag_storage::keys::{storage_key, ArtifactKind};
use detag_storage::memory::MemoryStorage;
use detag_storage::provider::StorageProvider;
use detag_testkit::TestCtx;
use detag_worker::dlq::RedisDeadLetterSink;
use detag_worker::envelope::JobEnvelope;
use detag_worker::queue_hooks::QueueHooks;
use detag_worker::registry::JobRegistry;
use detag_worker::storage_backend::StorageBackend;
use detag_worker::workers::{WorkerContext, WorkerServices};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use uuid::Uuid;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn fixture_bytes(name: &str) -> Vec<u8> {
    let path = repo_root()
        .join("crates")
        .join("engine")
        .join("tests")
        .join("fixtures")
        .join("detect-eval")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("fixture {}: {e}", path.display()))
}

/// Services for the handler: the test's pool, a lazy Redis
/// pool (the handler never touches Redis), the system clock,
/// the memory fake for storage, and the real engine on the
/// pinned prod pack.
fn services(ctx: &TestCtx, storage: StorageBackend) -> Arc<WorkerServices> {
    let pack_dir = repo_root().join("templates").join("prod");
    let pack = TemplatePack::load_pinned(&pack_dir, 1).expect("prod pack loads");
    let engine = DefaultEngine::new(pack, PositionPriors::default()).expect("engine builds");
    Arc::new(WorkerServices {
        pool: ctx.pool.clone(),
        redis: create_pool(&ctx.redis_url, &RedisPoolConfig::default()).expect("redis pool"),
        clock: Arc::new(SystemClock),
        reconcile_config: ReconcileConfig {
            enabled: true,
            audit_threshold_images: 10,
            audit_threshold_video_seconds: 60,
        },
        storage,
        engine: Arc::new(engine),
        storage_env: "dev".to_string(),
    })
}

fn context(ctx: &TestCtx, services: Arc<WorkerServices>) -> WorkerContext {
    let metrics = Metrics::new();
    let dlq_pool = create_pool(&ctx.redis_url, &RedisPoolConfig::default()).expect("dlq pool");
    WorkerContext {
        queue: "pipeline",
        hooks: QueueHooks::new(metrics.queue().clone()),
        registry: JobRegistry::new(),
        dlq: Arc::new(RedisDeadLetterSink::new(dlq_pool, "pf:test-dlq")),
        inflight: Arc::new(AtomicUsize::new(0)),
        services: Some(services),
    }
}

/// Seed a user + a `ready` upload (bytes in the fake) + a
/// queued `detect_only` job. Returns the ids and the upload's
/// storage key.
async fn seed_job(
    ctx: &TestCtx,
    storage: &StorageBackend,
    input: &[u8],
    mime: &str,
) -> (Uuid, Uuid, Uuid, String) {
    let user = users::create(&ctx.pool, "pip@example.com", "argon2id$placeholder")
        .await
        .expect("create user");
    let upload_id = Uuid::now_v7();
    let key = storage_key(
        "dev",
        Utc::now().date_naive(),
        &upload_id,
        ArtifactKind::Input,
        "png",
    )
    .expect("upload key builds");
    storage
        .put_bytes(&key, input.to_vec(), mime)
        .await
        .expect("seed upload bytes");
    let upload = uploads::create(
        &ctx.pool,
        &NewUpload {
            user_id: user.id,
            kind: "image",
            filename: "badge.png",
            bytes: input.len() as i64,
            sha256: "00",
            mime,
            storage_key: &key,
            parts: 1,
        },
    )
    .await
    .expect("create upload");
    uploads::set_status_guarded(&ctx.pool, upload.id, "pending_parts", "ready")
        .await
        .expect("upload ready")
        .expect("upload row after ready");
    let job = jobs::create(
        &ctx.pool,
        &NewJob {
            user_id: user.id,
            upload_id: Some(upload.id),
            kind: "image",
            mode: "detect_only",
            status: "queued",
            lane: "standard",
            params: json!({}),
            idempotency_key: None,
            key_id: None,
        },
    )
    .await
    .expect("create job");
    (user.id, upload.id, job.id, key)
}

async fn artifacts_for_job(ctx: &TestCtx, job_id: Uuid) -> Vec<(String, String, i64, String)> {
    sqlx::query_as::<_, (String, String, i64, String)>(
        "SELECT type, storage_key, bytes, sha256 FROM artifacts WHERE job_id = $1 ORDER BY type",
    )
    .bind(job_id)
    .fetch_all(&ctx.pool)
    .await
    .expect("artifacts for job")
}

fn envelope(job_id: Uuid, upload_id: Uuid, mode: &str) -> JobEnvelope {
    JobEnvelope::new(
        job_id,
        "pipeline",
        json!({"upload_id": upload_id, "mode": mode}),
    )
}

#[tokio::test]
async fn detect_only_pipeline_succeeds_end_to_end() {
    let ctx = TestCtx::new().await;
    let memory = Arc::new(MemoryStorage::new());
    let storage = StorageBackend::Memory(Arc::clone(&memory));
    let services = services(&ctx, storage.clone());
    let worker_ctx = context(&ctx, services);
    let input = fixture_bytes("badge-ai-generated-flat-light-corner.png");
    let (_user_id, upload_id, job_id, _key) = seed_job(&ctx, &storage, &input, "image/png").await;

    JobRegistry::new()
        .dispatch(&envelope(job_id, upload_id, "detect_only"), &worker_ctx)
        .await
        .expect("dispatch succeeds");

    let job = jobs::by_id(&ctx.pool, job_id)
        .await
        .expect("job loads")
        .expect("job row");
    assert_eq!(job.status, "succeeded", "job succeeded: {:?}", job.error);
    assert_eq!(job.progress, 1.0);
    assert!(job.finished_at.is_some());
    assert_eq!(job.stage, None, "a finished job is in no stage");

    let rows = artifacts_for_job(&ctx, job_id).await;
    assert_eq!(rows.len(), 3, "mask + detections + report: {rows:?}");
    let (types, keys): (Vec<_>, Vec<_>) = rows
        .iter()
        .map(|(t, k, _, _)| (t.as_str(), k.clone()))
        .unzip();
    assert_eq!(types, ["detections", "mask", "report"]);

    // The mask decodes as a PNG at the fixture dims, and is
    // non-empty (the badge was detected).
    let mask_key = &keys[1];
    let mask_bytes = storage
        .get_bytes(mask_key)
        .await
        .expect("mask bytes read back");
    let mask = image::load_from_memory(&mask_bytes).expect("mask decodes");
    assert_eq!((mask.width(), mask.height()), (800, 450));
    assert!(
        mask.to_luma8().pixels().any(|p| p[0] == 255),
        "mask is non-empty"
    );

    // The detections carry the badge; the report ties the
    // artifacts to the job and the mask hash matches.
    let detections_json: serde_json::Value =
        serde_json::from_slice(&storage.get_bytes(&keys[0]).await.expect("detections bytes"))
            .expect("detections parse");
    assert!(!detections_json["regions"]
        .as_array()
        .expect("regions")
        .is_empty());
    assert_eq!(detections_json["engine_version"], "engine-0.1.0");
    assert_eq!(detections_json["image_width"], 800);

    let report: serde_json::Value =
        serde_json::from_slice(&storage.get_bytes(&keys[2]).await.expect("report bytes"))
            .expect("report parses");
    assert_eq!(report["job_id"], job_id.to_string());
    assert_eq!(report["mode"], "detect_only");
    assert_eq!(report["input"]["format"], "image/png");
    assert_eq!(report["input"]["width"], 800);
    assert_eq!(report["input"]["height"], 450);
    let mask_sha = rows
        .iter()
        .find(|(t, _, _, _)| t == "mask")
        .expect("mask row")
        .3
        .clone();
    assert_eq!(report["mask_sha256"], mask_sha);
    assert!(report["timings"]["total_ms"].as_u64().is_some());

    // The artifacts expire on the Free plan's TTL (6 h).
    let expires: chrono::DateTime<Utc> =
        sqlx::query_scalar("SELECT expires_at FROM artifacts WHERE job_id = $1 AND type = 'mask'")
            .bind(job_id)
            .fetch_one(&ctx.pool)
            .await
            .expect("mask expiry");
    let ttl = expires - Utc::now();
    assert!(
        ttl > Duration::hours(5) && ttl < Duration::hours(7),
        "mask expires in ~6 h, got {ttl:?}"
    );

    ctx.close().await;
}

#[tokio::test]
async fn detect_only_garbage_input_fails_the_job() {
    let ctx = TestCtx::new().await;
    let storage = StorageBackend::Memory(Arc::new(MemoryStorage::new()));
    let services = services(&ctx, storage.clone());
    let worker_ctx = context(&ctx, services);
    let (_user_id, upload_id, job_id, _key) =
        seed_job(&ctx, &storage, b"this is not an image at all", "image/png").await;

    JobRegistry::new()
        .dispatch(&envelope(job_id, upload_id, "detect_only"), &worker_ctx)
        .await
        .expect("dispatch acks a deterministic failure");

    let job = jobs::by_id(&ctx.pool, job_id)
        .await
        .expect("job loads")
        .expect("job row");
    assert_eq!(job.status, "failed");
    let error = job.error.expect("failure document");
    assert!(error.get("code").is_some(), "code in {error}");
    assert!(
        artifacts_for_job(&ctx, job_id).await.is_empty(),
        "no artifacts"
    );

    ctx.close().await;
}

#[tokio::test]
async fn detect_only_unknown_mode_fails_closed() {
    let ctx = TestCtx::new().await;
    let storage = StorageBackend::Memory(Arc::new(MemoryStorage::new()));
    let services = services(&ctx, storage.clone());
    let worker_ctx = context(&ctx, services);
    let input = fixture_bytes("badge-ai-generated-flat-light-corner.png");
    let (_user_id, upload_id, job_id, _key) = seed_job(&ctx, &storage, &input, "image/png").await;

    JobRegistry::new()
        .dispatch(&envelope(job_id, upload_id, "full"), &worker_ctx)
        .await
        .expect("dispatch acks a deterministic failure");

    let job = jobs::by_id(&ctx.pool, job_id)
        .await
        .expect("job loads")
        .expect("job row");
    assert_eq!(job.status, "failed");
    assert_eq!(
        job.error.expect("failure document")["code"],
        "unsupported_mode"
    );
    assert!(
        artifacts_for_job(&ctx, job_id).await.is_empty(),
        "no artifacts"
    );

    ctx.close().await;
}

#[tokio::test]
async fn detect_only_hints_run_union_mode() {
    let ctx = TestCtx::new().await;
    let storage = StorageBackend::Memory(Arc::new(MemoryStorage::new()));
    let services = services(&ctx, storage.clone());
    let worker_ctx = context(&ctx, services);
    let input = fixture_bytes("badge-ai-generated-flat-light-corner.png");
    let (_user_id, upload_id, job_id, _key) = seed_job(&ctx, &storage, &input, "image/png").await;

    // A hint box over the badge: Union mode runs the hint
    // regions alongside the template detections.
    let envelope = JobEnvelope::new(
        job_id,
        "pipeline",
        json!({
            "upload_id": upload_id,
            "mode": "detect_only",
            "hints": [{"type": "box", "coords": [312, 322, 480, 120]}],
        }),
    );
    JobRegistry::new()
        .dispatch(&envelope, &worker_ctx)
        .await
        .expect("dispatch succeeds");

    let job = jobs::by_id(&ctx.pool, job_id)
        .await
        .expect("job loads")
        .expect("job row");
    assert_eq!(job.status, "succeeded", "job succeeded: {:?}", job.error);
    assert_eq!(artifacts_for_job(&ctx, job_id).await.len(), 3);

    ctx.close().await;
}

#[tokio::test]
async fn detect_only_redelivery_after_terminal_acks_without_rewriting() {
    let ctx = TestCtx::new().await;
    let storage = StorageBackend::Memory(Arc::new(MemoryStorage::new()));
    let services = services(&ctx, storage.clone());
    let worker_ctx = context(&ctx, services);
    let input = fixture_bytes("badge-ai-generated-flat-light-corner.png");
    let (_user_id, upload_id, job_id, _key) = seed_job(&ctx, &storage, &input, "image/png").await;
    let env = envelope(job_id, upload_id, "detect_only");

    JobRegistry::new()
        .dispatch(&env, &worker_ctx)
        .await
        .expect("first dispatch succeeds");
    JobRegistry::new()
        .dispatch(&env, &worker_ctx)
        .await
        .expect("redelivery acks");

    let job = jobs::by_id(&ctx.pool, job_id)
        .await
        .expect("job loads")
        .expect("job row");
    assert_eq!(job.status, "succeeded");
    assert_eq!(
        artifacts_for_job(&ctx, job_id).await.len(),
        3,
        "a redelivery writes nothing twice"
    );

    ctx.close().await;
}
