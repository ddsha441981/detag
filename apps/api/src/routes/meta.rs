//! Meta routes (P0-064): `/healthz`, `/readyz`.
//!
//! Unversioned and unauthenticated by design: orchestrators and
//! load balancers must reach them without credentials. These
//! two are the only real (non-stub) handlers in the router
//! today.

use axum::{extract::State, http::StatusCode, response::Json, routing::get, Router};
use detag_core::db::{db_health, ComponentHealth, Readiness};
use detag_core::redis::redis_health;
use detag_storage::health::storage_health;

use crate::openapi::openapi_json;
use crate::AppState;

/// Liveness: the process answers. Readiness (below) is the
/// dependency check.
#[utoipa::path(
    get,
    path = "/healthz",
    responses(
        (status = 200, description = "Process is alive", body = String, content_type = "text/plain")
    ),
    tag = "meta"
)]
pub(crate) async fn healthz() -> &'static str {
    "ok"
}

/// Readiness (P0-035 db, P0-046 redis, P0-066 storage + models;
/// FR-X-02): 200 when every component is ok, 503 otherwise. The
/// three live probes run concurrently — each is bounded by its own
/// 2 s timeout, so the worst case is ~2 s, not ~6 s. The models
/// outcome is verified once at boot (P2-045, ADR-0107) and served
/// here from the stored value with a fresh latency — re-hashing
/// the 208 MB big-lama entry per call cost ~11 s in debug and
/// timed out the probe client. Every component reports its probe
/// latency in `latency_ms` (P0-066). The body is always the same
/// JSON — the status code is the signal, the body is the diagnosis.
#[utoipa::path(
    get,
    path = "/readyz",
    responses(
        (status = 200, description = "All components ok", body = Readiness),
        (status = 503, description = "One or more components down", body = Readiness)
    ),
    tag = "meta"
)]
pub(crate) async fn readyz(State(state): State<AppState>) -> (StatusCode, Json<Readiness>) {
    let models = match &state.models_check {
        Some((ok, detail)) => {
            ComponentHealth::timed("models", *ok, detail.clone(), std::time::Instant::now())
        }
        None => ComponentHealth::timed(
            "models",
            false,
            "models not verified at boot".to_string(),
            std::time::Instant::now(),
        ),
    };
    let (db, redis, storage) = tokio::join!(
        db_health(&state.pool),
        redis_health(&state.settings.redis_url),
        storage_health(&state.storage),
    );
    let report = Readiness::from_components(vec![db, redis, storage, models]);
    let status = if report.is_ok() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(report))
}

/// The meta nest: unversioned health + readiness at the root, plus
/// the generated OpenAPI document (P0-067 — always on, including
/// prod; only the interactive UI at `/docs` is gated).
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/openapi.json", get(openapi_json))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use detag_core::config::Settings;
    use detag_core::metrics::Metrics;
    use tower::ServiceExt;

    /// The models component of a `/readyz` body, by name.
    fn models_component(json: &serde_json::Value) -> &serde_json::Value {
        json["components"]
            .as_array()
            .expect("components is an array")
            .iter()
            .find(|c| c["name"] == "models")
            .expect("models component present")
    }

    async fn get_readyz(state: AppState) -> serde_json::Value {
        let app = crate::build_router(state, Metrics::new());
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("oneshot /readyz");
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("read body");
        serde_json::from_slice(&body).expect("/readyz body is JSON")
    }

    /// P2-045: `/readyz` serves the boot-time models outcome
    /// verbatim — a stored detail string comes back unchanged
    /// with a ~0 ms latency, which a live re-hash of `./models`
    /// could never produce (that dir has no model files, so a
    /// re-hash would report pp-ocrv5 missing instead).
    #[tokio::test]
    async fn readyz_serves_the_boot_time_models_outcome() {
        let settings = Settings::default();
        let state = AppState::from_settings(&settings)
            .expect("test state builds")
            .with_models_check(true, "2 model(s) verified".to_string());
        let json = get_readyz(state).await;
        let models = models_component(&json);
        assert_eq!(models["ok"], true);
        assert_eq!(models["detail"], "2 model(s) verified");
        assert!(
            models["latency_ms"].as_u64().expect("latency is a number") < 2050,
            "serving the stored outcome must be fast: {json}"
        );
    }

    /// P2-045: a state that never went through `main()`'s boot
    /// verification reports models as unverified (fail-closed),
    /// never as ok — `/readyz` must not claim a check that did
    /// not happen.
    #[tokio::test]
    async fn readyz_without_boot_verification_reports_models_unchecked() {
        let settings = Settings::default();
        let state = AppState::from_settings(&settings).expect("test state builds");
        assert!(
            state.models_check.is_none(),
            "from_settings verifies nothing"
        );
        let json = get_readyz(state).await;
        let models = models_component(&json);
        assert_eq!(models["ok"], false);
        assert_eq!(models["detail"], "models not verified at boot");
    }
}
