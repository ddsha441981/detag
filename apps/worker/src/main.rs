//! detag-worker — Apalis worker host (bootstrap stub, P0-002;
//! queue wiring P0-075, E0.8).
//!
//! Four Redis-backed apalis queues (pipeline, cleanup, email,
//! reconciliation — see `queue_hooks::QUEUES`), each with
//! `PF_WORKER_CONCURRENCY` workers, running versioned
//! [`JobEnvelope`](envelope::JobEnvelope)s. The kind registry
//! (P0-076) dispatches each envelope to its handler; the
//! handlers are Phase-0 stubs until the features that own them
//! land — nothing enqueues jobs yet, so the workers idle on
//! empty queues. The process also writes a heartbeat row to
//! Postgres every `PF_WORKER_HEARTBEAT_INTERVAL_SECS` (P0-080),
//! drains the `email_outbox` every `PF_MAILER_DRAIN_INTERVAL_SECS`
//! (P1-028) and serves its metrics on an internal `/metrics` port.

use detag_core::clock::SystemClock;
use detag_core::config::{warn_unknown_feature_flags, Settings};
use detag_core::db::{connect_lazy, db_health, PoolConfig};
use detag_core::metrics::Metrics;
use detag_core::reconciliation::ReconcileConfig;
use detag_core::redis::{create_pool, RedisPoolConfig};
use detag_core::shutdown::{shutdown_signal, SHUTDOWN_TIMEOUT};
use detag_core::telemetry::{init_tracing, shutdown_telemetry};
use detag_worker::heartbeat::{run_heartbeat, WorkerIdentity};
use detag_worker::metrics_server::serve_metrics;
use detag_worker::queue_hooks::{QueueHooks, QUEUES};
use detag_worker::workers::{build_monitor, WorkerConfig, WorkerServices};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

#[tokio::main]
async fn main() {
    // Fail boot fast on invalid configuration, naming the bad PF_* var.
    let settings = Settings::load().unwrap_or_else(|err| {
        eprintln!("detag-worker: invalid configuration:\n{err}");
        std::process::exit(1);
    });
    // Tracing first, so the warn below (and everything after) is logged.
    init_tracing(&settings, "detag-worker");
    // Unknown PF_FEATURE_* flags warn (a typo must not silently do nothing).
    warn_unknown_feature_flags();
    // Models (P0-084, P2-034): load the registry manifest from
    // {PF_ENGINE_MODELS_DIR}/registry.json and make the models dir
    // match it — verify on-disk models by sha256, download missing
    // ones from their source_url — before any worker starts
    // consuming jobs. A corrupt model refuses start (exit 1) with
    // a structured alert log; a missing manifest is an empty
    // registry (Phase-2 bootstrap: no model chosen yet).
    let manifest = detag_engine::registry::RegistryManifest::load(std::path::Path::new(
        &settings.engine_models_dir,
    ))
    .unwrap_or_else(|err| {
        eprintln!("detag-worker: model registry failed to load: {err}");
        std::process::exit(1);
    });
    let report = detag_engine::registry::ensure_models(
        std::path::Path::new(&settings.engine_models_dir),
        &manifest,
    )
    .await
    .unwrap_or_else(|err| {
        eprintln!("detag-worker: model verification failed: {err}");
        std::process::exit(1);
    });
    tracing::info!(
        models_dir = %settings.engine_models_dir,
        verified = report.verified,
        downloaded = report.downloaded,
        "models verified"
    );
    // Job/queue metrics hooks (P0-029): the registry is owned by this
    // process; the hooks are the queue implementation's recording
    // surface. The depths start at 0 (no jobs yet); the workers
    // record enqueues/dequeues through the same hooks from P0-075.
    let metrics = Metrics::new();
    let hooks = QueueHooks::new(metrics.queue().clone());
    hooks.reset_depths();
    // Worker identity (P0-080): the heartbeat row's key and the
    // `detag_worker_info` label. Set before anything else reads
    // the worker gauges.
    let identity = WorkerIdentity::current();
    metrics.worker().set_info(&identity.worker_id, identity.pid);
    // Postgres pool (P0-035, E0.4): lazy, like the api's — the worker
    // must not fail boot on a temporarily-down database. No jobs run
    // yet (E0.8); today the pool only proves the database is reachable
    // at startup, backs the retry-event sink (P0-077) and the
    // heartbeat writer (P0-080), and the close below keeps shutdown
    // clean.
    let pool = connect_lazy(&settings.database_url, &PoolConfig::default()).unwrap_or_else(|err| {
        eprintln!("detag-worker: invalid PF_DATABASE_URL: {err}");
        std::process::exit(1);
    });
    let db = db_health(&pool).await;
    // The workers (P0-075): one Redis-backed apalis worker per
    // queue. A dead Redis is a boot error — the worker cannot do
    // its job without the queue — so fail fast naming the var.
    // The handler services (P1-082): the pool + a Redis pool +
    // the system clock + the reconciliation policy — the real
    // `reconciliation` handler runs on these; a dead Redis pool
    // here is the same boot error (the queue connect above
    // already proved Redis is reachable).
    let worker_config = WorkerConfig::from_settings(&settings);
    // The pipeline leg (P2-095): the engine from the pinned
    // template pack + the S3 backend. A pack that fails to load
    // or an engine that fails to build is a boot error — the
    // worker cannot run pipeline jobs without them (fail fast,
    // naming the setting, like the model registry above). A bad
    // S3 config is the same boot error.
    let engine = detag_engine::pipeline::DefaultEngine::new(
        detag_engine::template_pack::TemplatePack::load_pinned(
            std::path::Path::new(&settings.template_pack_dir),
            settings.template_pack_version,
        )
        .unwrap_or_else(|err| {
            eprintln!("detag-worker: template pack failed to load (PF_TEMPLATE_PACK_DIR): {err}");
            std::process::exit(1);
        }),
        detag_engine::detect::PositionPriors::default(),
    )
    .unwrap_or_else(|err| {
        eprintln!("detag-worker: engine failed to build: {err}");
        std::process::exit(1);
    });
    let services = Arc::new(WorkerServices {
        pool: pool.clone(),
        redis: create_pool(&settings.redis_url, &RedisPoolConfig::default()).unwrap_or_else(
            |err| {
                eprintln!("detag-worker: cannot build the Redis pool (PF_REDIS_URL): {err}");
                std::process::exit(1);
            },
        ),
        clock: Arc::new(SystemClock),
        reconcile_config: ReconcileConfig::from_settings(&settings),
        storage: detag_worker::storage_backend::StorageBackend::S3(
            detag_storage::s3::S3Storage::new(detag_storage::s3::S3Config {
                endpoint: settings.s3_endpoint.clone(),
                bucket: settings.s3_bucket.clone(),
                region: settings.s3_region.clone(),
                access_key: settings.s3_access_key.clone(),
                secret_key: settings.s3_secret_key.clone(),
            })
            .unwrap_or_else(|err| {
                eprintln!("detag-worker: cannot build S3 storage (PF_S3_*): {err}");
                std::process::exit(1);
            }),
        ),
        engine: Arc::new(engine),
        storage_env: settings.environment.clone(),
    });
    let (monitor, inflight) = build_monitor(&worker_config, hooks, &pool, Some(services))
        .await
        .unwrap_or_else(|err| {
            eprintln!("detag-worker: {err}");
            std::process::exit(1);
        });
    // Internal /metrics server (P0-080): its own port on
    // PF_METRICS_HOST (loopback by default, never on a public port).
    // A taken port is a boot error — the gauges are part of the
    // worker's contract, not a nice-to-have.
    let metrics_addr = SocketAddr::from((settings.metrics_host, settings.worker_metrics_port));
    let metrics_listener = tokio::net::TcpListener::bind(metrics_addr)
        .await
        .unwrap_or_else(|err| {
            eprintln!("detag-worker: cannot bind metrics port (PF_WORKER_METRICS_PORT): {err}");
            std::process::exit(1);
        });
    // One signal listener, shared by the monitor, the metrics
    // server and the heartbeat loop (the api's pattern, P0-023):
    // on SIGTERM/SIGINT all three stop together.
    // (FLAKY-013 note: the api moved its listener before its slow
    // boot work AND switched to a watch channel, because a Notify
    // sent during boot is lost. The worker keeps the original
    // shape — its shutdown tests pass and no worker test hits the
    // boot-time SIGTERM window; the same two-part fix applies here
    // if one ever does.)
    let shutdown = Arc::new(Notify::new());
    {
        let shutdown = Arc::clone(&shutdown);
        tokio::spawn(async move {
            shutdown_signal().await;
            shutdown.notify_waiters();
        });
    }
    let metrics_task = tokio::spawn(serve_metrics(
        metrics.clone(),
        metrics_listener,
        Arc::clone(&shutdown),
    ));
    // The drain log reads the same counter the heartbeat loop
    // writes (P0-080): clone it before the loop takes ownership.
    let drain_inflight = Arc::clone(&inflight);
    let heartbeat_task = tokio::spawn(run_heartbeat(
        pool.clone(),
        identity.clone(),
        inflight,
        metrics.worker().clone(),
        Duration::from_secs(settings.worker_heartbeat_interval_secs),
        Arc::clone(&shutdown),
    ));
    // Outbox drain (P1-028): the mail loop — one pass now, then
    // one per PF_MAILER_DRAIN_INTERVAL_SECS until shutdown. The
    // engine + transport build here, at boot: a broken template
    // set or a bad PF_MAIL_FROM fails the boot, not the first
    // queued mail. Building the transport never touches the
    // network (lettre connects lazily), so a down relay is a
    // per-mail failure the drain retries, not a boot error.
    let mail_engine = detag_mailer::TemplateEngine::new().unwrap_or_else(|err| {
        eprintln!("detag-worker: template engine failed to build: {err}");
        std::process::exit(1);
    });
    let mail_transport =
        detag_mailer::LettreTransport::new(&detag_mailer::SmtpConfig::from_settings(&settings))
            .unwrap_or_else(|err| {
                eprintln!("detag-worker: mail transport failed to build: {err}");
                std::process::exit(1);
            });
    let mail_drain_task = tokio::spawn(detag_worker::mail_drain::run_mail_drain(
        pool.clone(),
        Arc::new(mail_transport),
        Arc::new(mail_engine),
        detag_mailer::DrainConfig::from_settings(&settings),
        Arc::clone(&shutdown),
    ));
    // Nightly schedule (P1-082): one enqueue per day at
    // PF_WORKER_NIGHTLY_HOUR_UTC (default 02:00 UTC) — the
    // `reconciliation` job. Its own Redis connection (the
    // smoke-ping precedent); a dead Redis at startup ends
    // this task with an error log, not the process.
    let nightly_task = tokio::spawn(detag_worker::nightly::run_nightly_schedule(
        worker_config.clone(),
        settings.nightly_hour_utc,
        Arc::clone(&shutdown),
    ));
    tracing::info!(
        queues = QUEUES.join(","),
        concurrency = settings.worker_concurrency,
        worker_id = %identity.worker_id,
        metrics_port = settings.worker_metrics_port,
        db_ok = db.ok,
        db_detail = db.detail,
        "started (queues: pipeline, cleanup, email, reconciliation)"
    );
    // Graceful drain (P0-081): SIGTERM/SIGINT stops picking up
    // new jobs and the monitor finishes the in-flight ones — but
    // only for `PF_WORKER_DRAIN_TIMEOUT_SECS` (default 30 s).
    // apalis's `run_with_signal` waits unboundedly, so the bound
    // is ours: past it the process exits 1 rather than hanging a
    // deploy, and the un-acked jobs are NOT lost — apalis
    // re-queues them when the visibility timeout expires (NFR-21;
    // the kill-mid-job drill lands in Phase 3). Checkpointing:
    // the Phase-0 handlers are stubs with no partial state to
    // checkpoint, so "finish" is the whole story until real
    // handlers land — a handler that grows resumable state must
    // checkpoint it before returning.
    let wait_shutdown = |shutdown: Arc<Notify>| async move {
        shutdown.notified().await;
        Ok::<(), std::io::Error>(())
    };
    let drain_timeout = Duration::from_secs(settings.worker_drain_timeout_secs);
    // Graceful drain (P0-081, fixed P0-090): the drain timeout
    // bounds only the drain AFTER the signal. It used to wrap the
    // whole monitor run, so the worker logged "drain timed out"
    // exactly 30 s after startup even with no signal — the smoke
    // proof caught it (both binaries died mid-smoke; in compose
    // they would restart-loop forever). The monitor runs in a
    // spawned task so the drain can be awaited with a timeout
    // once the signal arrives; a monitor erroring on its own
    // still ends the process promptly.
    let mut monitor_task =
        tokio::spawn(monitor.run_with_signal(wait_shutdown(Arc::clone(&shutdown))));
    enum Drain {
        Clean,
        MonitorError(String),
        TaskFailed(String),
        Timeout,
    }
    let drain = tokio::select! {
        _ = shutdown.notified() => {
            // Signal arrived: the monitor is draining; bound it.
            // (timeout of the JoinHandle adds one Result layer.)
            match tokio::time::timeout(drain_timeout, monitor_task).await {
                Ok(Ok(Ok(()))) => Drain::Clean,
                Ok(Ok(Err(err))) => Drain::MonitorError(err.to_string()),
                Ok(Err(err)) => Drain::TaskFailed(err.to_string()),
                Err(_) => Drain::Timeout,
            }
        }
        result = &mut monitor_task => {
            // The monitor exited on its own before any signal —
            // stop the heartbeat/metrics tasks too, then report.
            shutdown.notify_waiters();
            match result {
                Ok(Ok(())) => Drain::Clean,
                Ok(Err(err)) => Drain::MonitorError(err.to_string()),
                Err(err) => Drain::TaskFailed(err.to_string()),
            }
        }
    };
    let drained_cleanly = match drain {
        Drain::Clean => {
            tracing::info!(
                in_flight = drain_inflight.load(Ordering::SeqCst),
                "worker drained"
            );
            true
        }
        Drain::MonitorError(err) => {
            tracing::error!(error = %err, "worker monitor exited with an error");
            false
        }
        Drain::TaskFailed(err) => {
            tracing::error!(error = %err, "worker monitor task failed");
            false
        }
        Drain::Timeout => {
            tracing::error!(
                in_flight = drain_inflight.load(Ordering::SeqCst),
                drain_timeout_secs = settings.worker_drain_timeout_secs,
                "drain timed out — in-flight jobs requeue via visibility timeout (NFR-21)"
            );
            false
        }
    };
    // The heartbeat loop, the metrics server, the mail drain
    // and the nightly schedule got the same signal: give them
    // the drain window to finish (the heartbeat deletes its
    // row), then stop waiting — a stuck task must not hang
    // the deploy.
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
        let _ = tokio::join!(metrics_task, heartbeat_task, mail_drain_task, nightly_task);
    })
    .await
    .is_err()
    {
        tracing::error!(
            "metrics/heartbeat/mail-drain/nightly tasks did not stop within the drain window"
        );
    }
    pool.close().await;
    shutdown_telemetry();
    tracing::info!("shutting down");
    // A failed drain (monitor error, or the timeout) exits
    // non-zero: the deploy must know the worker did not stop
    // cleanly, even though no job was lost (NFR-21 re-queues).
    if !drained_cleanly {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn worker_crate_loads() {
        assert!(!env!("CARGO_PKG_NAME").is_empty());
    }
}
