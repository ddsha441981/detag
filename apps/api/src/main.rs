//! detag-api binary: load settings, build the state, serve the
//! router from the lib on two listeners (P0-063, E0.7).

use detag_api::{build_router, metrics::metrics_router, AppState};
use detag_core::config::{warn_unknown_feature_flags, Settings};
use detag_core::metrics::Metrics;
use detag_core::shutdown::{shutdown_signal, SHUTDOWN_TIMEOUT};
use detag_core::telemetry::{init_tracing, shutdown_telemetry};
use detag_engine::registry::models_health;
use std::net::SocketAddr;
use tokio::sync::watch;

#[tokio::main]
async fn main() {
    // Fail boot fast on invalid configuration, naming the bad PF_* var.
    let settings = Settings::load().unwrap_or_else(|err| {
        eprintln!("detag-api: invalid configuration:\n{err}");
        std::process::exit(1);
    });
    // Tracing first, so the warn below (and everything after) is logged.
    init_tracing(&settings, "detag-api");
    // Unknown PF_FEATURE_* flags warn (a typo must not silently do nothing).
    warn_unknown_feature_flags();
    // One signal listener, shared by both servers (FLAKY-013): it is
    // spawned HERE, before the slow boot work (models_health takes
    // ~5-15 s in a debug build), not next to the servers — tokio
    // installs the SIGTERM/SIGINT handlers when the spawned task is
    // first polled, so a SIGTERM arriving during boot used to kill
    // the process with its default disposition (exit 143) instead
    // of draining cleanly. The metrics test hit this three times:
    // its healthz poll was answered by a foreign api while its own
    // child was still booting, and its SIGTERM landed before the
    // handler existed. Spawning the listener first closes that
    // window: any SIGTERM after process start is captured.
    // The notification is a `watch` channel, not a `Notify`: a
    // `Notify::notify_waiters` sent while main is still booting
    // (no waiter registered yet) is LOST — the process would
    // ignore the SIGTERM and run forever. A watch channel holds
    // the value, so a signal that arrives during boot is still
    // seen by the servers and the drain below once they start.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });
    let metrics = Metrics::new();
    // The state (P0-063): pool + redis pool + storage + settings +
    // clock. Construction is lazy where it can be (a down Postgres
    // or Redis does NOT fail boot — /readyz reports it) and fails
    // fast only on malformed configuration. The error message is a
    // static string per failure — it never echoes a URL or secret.
    let state = AppState::from_settings(&settings).unwrap_or_else(|err| {
        eprintln!("detag-api: cannot build state: {err}");
        std::process::exit(1);
    });
    // Models verified once at boot (P2-045, ADR-0107): /readyz
    // must not re-hash the registered models per call — the
    // 208 MB big-lama entry costs ~11 s in a debug build, over
    // the probe client's 10 s read timeout (verify attempt 3
    // failed all four readyz tests on it). The worker's
    // ensure_models precedent: verify once here, serve the
    // stored outcome from /readyz. An unhealthy registry does
    // NOT fail boot (lazy-boot philosophy: /readyz reports it).
    let models = models_health(&settings.engine_models_dir).await;
    if models.ok {
        tracing::info!(detail = %models.detail, "models verified at boot");
    } else {
        tracing::warn!(detail = %models.detail, "models unhealthy at boot; /readyz will report it");
    }
    let state = state.with_models_check(models.ok, models.detail);
    let pool = state.pool.clone();
    let app = build_router(state, metrics.clone());
    let addr = SocketAddr::from((settings.api_host, settings.api_port));
    tracing::info!(addr = %addr, "listening");
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();

    // Internal /metrics server (P0-026, FR-X-02): its own port on
    // PF_METRICS_HOST, never on the public api port. In compose the
    // metrics port is reachable only on the internal network (E0.9);
    // natively it stays on loopback.
    let metrics_addr = SocketAddr::from((settings.metrics_host, settings.metrics_port));
    tracing::info!(addr = %metrics_addr, "metrics listening");
    let metrics_listener = tokio::net::TcpListener::bind(metrics_addr).await.unwrap();

    // A `watch` receiver: `wait_for` returns at once if the signal
    // already arrived (even during boot, before this closure existed);
    // if the sender is gone it errors and the drain still proceeds
    // (fail-open to shutdown, never hang).
    let wait_shutdown = |mut shutdown_rx: watch::Receiver<bool>| async move {
        let _ = shutdown_rx.wait_for(|shutdown| *shutdown).await;
    };
    // Graceful shutdown (P0-023, fixed P0-090): SHUTDOWN_TIMEOUT
    // bounds only the drain AFTER the signal. It used to wrap the
    // whole server run (`timeout(SHUTDOWN_TIMEOUT, join!(...))`),
    // so the api force-exited 30 s after startup even with no
    // signal — the smoke proof caught it (both binaries died
    // mid-smoke; in compose they would restart-loop forever).
    // The servers run in a spawned task so the drain can be
    // awaited with a timeout once the signal arrives; a server
    // erroring on its own still ends the process promptly.
    // The pool closes first (P0-035): in-flight queries finish,
    // idle connections drop, then the servers stop.
    // The socket address is captured per connection
    // (`ConnectInfo`) so the rate limiter (P0-103) can fall back
    // to it when `X-Forwarded-For` is absent.
    let api_server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(wait_shutdown(shutdown_rx.clone()));
    let metrics_server = axum::serve(metrics_listener, metrics_router(metrics))
        .with_graceful_shutdown(wait_shutdown(shutdown_rx.clone()));
    let mut servers = tokio::spawn(async move { tokio::join!(api_server, metrics_server) });
    enum End {
        Clean,
        ServeFailed(std::io::Result<()>, std::io::Result<()>),
        TaskFailed(tokio::task::JoinError),
        DrainTimeout,
    }
    let mut shutdown_wait = shutdown_rx.clone();
    let end = tokio::select! {
        _ = async { let _ = shutdown_wait.wait_for(|shutdown| *shutdown).await; } => {
            // Signal arrived: the servers are draining; bound it.
            match tokio::time::timeout(SHUTDOWN_TIMEOUT, servers).await {
                Ok(Ok((Ok(()), Ok(())))) => End::Clean,
                Ok(Ok((api, metrics))) => End::ServeFailed(api, metrics),
                Ok(Err(err)) => End::TaskFailed(err),
                Err(_) => End::DrainTimeout,
            }
        }
        result = &mut servers => {
            // A server exited on its own (serve error) before any
            // signal — report it, don't wait for a signal that may
            // never come.
            match result {
                Ok((Ok(()), Ok(()))) => End::Clean,
                Ok((api, metrics)) => End::ServeFailed(api, metrics),
                Err(err) => End::TaskFailed(err),
            }
        }
    };
    match end {
        End::Clean => {
            pool.close().await;
            shutdown_telemetry();
            tracing::info!("shut down gracefully");
        }
        End::ServeFailed(api, metrics) => {
            pool.close().await;
            if let Err(err) = api {
                eprintln!("detag-api serve error: {err}");
            }
            if let Err(err) = metrics {
                eprintln!("detag-api metrics serve error: {err}");
            }
            std::process::exit(1);
        }
        End::TaskFailed(err) => {
            eprintln!("detag-api server task failed: {err}");
            std::process::exit(1);
        }
        End::DrainTimeout => {
            eprintln!("detag-api shutdown timed out after {SHUTDOWN_TIMEOUT:?}; forcing exit");
            std::process::exit(1);
        }
    }
}
