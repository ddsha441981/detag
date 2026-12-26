//! P2-093: the hint validation UX contract on `POST /v1/jobs`.
//!
//! The web console needs field-level failures, not a bare
//! "invalid hints": every hint rejection is 400 `PF-2008`
//! with `field_errors` — one entry naming the exact field
//! (`hints[2].coords`, `hints[0].label`), a stable code,
//! and a generic message. The seven tests:
//!
//! - `hints_with_auto_mode_is_400_pf2008` — hints + `auto`
//!   is 400 `PF-2008`, `field_errors[0]` is `hints` /
//!   `hints_not_allowed_for_mode` (ADR-0153 §4: the API
//!   layer rejects the combination first — the engine
//!   must never silently drop user input).
//! - `hints_with_metadata_only_mode_is_400_pf2008` —
//!   hints + `metadata_only` is the same 400 (ADR-0153
//!   §2: metadata_only never touches regions).
//! - `hint_box_out_of_bounds_is_400_with_coords_field_error`
//!   — a box past the stored image edge is 400 with
//!   `hints[0].coords` / `box_out_of_bounds`.
//! - `hint_label_too_long_is_400_with_label_field_error`
//!   — a 129-char label is 400 with `hints[0].label` /
//!   `label_too_long`.
//! - `too_many_hints_is_400_with_hints_field_error` — 51
//!   hints is 400 with `hints` / `too_many_hints`.
//! - `valid_hints_reach_stub` — a valid hint in `manual`
//!   mode reaches the stub's 501 (with the quota headers).
//! - `hints_without_probed_dims_are_not_rejected` — an
//!   upload with no probed dims yet skips the bounds check
//!   (the engine still validates at prepare time).

mod common;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use common::{TestApp, TestFixtures};
use detag_core::repos::uploads;
use serde_json::{json, Value};
use uuid::Uuid;

/// The request id: a valid UUID, echoed by the middleware.
const REQUEST_ID: &str = "123e4567-e89b-42d3-a456-426614174109";

/// The password every test user registers with.
const PASSWORD: &str = "correct horse battery staple";

/// Test settings: the register flow needs a ToS version; the
/// key bucket is generous so the suite asserts hint
/// outcomes, not rate limits.
async fn hint_app() -> TestApp {
    let fixtures = TestFixtures::from_env().await;
    let mut settings = fixtures.settings();
    settings.disposable_email_domains = "mailinator.com".to_string();
    settings.tos_current_version = "v1".to_string();
    settings.api_key_rate_limit_burst = 1000;
    settings.api_key_rate_limit_refill_per_min = 1000;
    TestApp::spawn_with_fixtures_and_settings(fixtures, settings).await
}

fn unique_email(prefix: &str) -> String {
    format!("{prefix}-{}@example.com", Uuid::now_v7())
}

/// A per-test client identity (TEST-NET-3; the middleware and
/// the lockout treat the XFF first entry as an opaque key, so
/// a UUID suffix is a valid distinct address here — FLAKY-006).
fn unique_xff() -> String {
    format!("203.0.113.{}", Uuid::now_v7())
}

/// Register a user, return its id.
async fn register_user(app: &TestApp, email: &str) -> Uuid {
    let body = json!({
        "email": email,
        "password": PASSWORD,
        "accept_tos_version": "v1",
        "accept_aup_version": "v1",
    });
    let res = app
        .request(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/auth/register")
                .header("x-request-id", REQUEST_ID)
                .header("x-forwarded-for", unique_xff())
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    res.json()["id"].as_str().unwrap().parse().unwrap()
}

/// Log in, return the access token.
async fn login_token(app: &TestApp, email: &str) -> String {
    let body = json!({
        "email": email,
        "password": PASSWORD,
    });
    let res = app
        .request(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/auth/login")
                .header("x-request-id", REQUEST_ID)
                .header("x-forwarded-for", unique_xff())
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    res.json()["access_token"].as_str().unwrap().to_string()
}

/// Register + log in; return (user id, token).
async fn authed_user(app: &TestApp, prefix: &str) -> (Uuid, String) {
    let email = unique_email(prefix);
    let id = register_user(app, &email).await;
    let token = login_token(app, &email).await;
    (id, token)
}

/// Seed an image upload for the user, with probed dims when
/// given. Dims are set with an UPDATE — `NewUpload` carries
/// none (they are filled in on complete in Phase 3).
async fn seed_upload(app: &TestApp, user_id: Uuid, dims: Option<(i32, i32)>) -> Uuid {
    let upload = uploads::create(
        &app.pool,
        &uploads::NewUpload {
            user_id,
            kind: "image",
            filename: "a.png",
            bytes: 100,
            sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            mime: "image/png",
            storage_key: "test/hint-seed",
            parts: 1,
        },
    )
    .await
    .expect("seed upload");
    if let Some((w, h)) = dims {
        sqlx::query("UPDATE uploads SET width = $2, height = $3 WHERE id = $1")
            .bind(upload.id)
            .bind(w)
            .bind(h)
            .execute(&app.pool)
            .await
            .expect("seed upload dims");
    }
    upload.id
}

/// POST /v1/jobs with a JSON body as the user.
async fn post_job(app: &TestApp, token: &str, body: Value) -> common::TestResponse {
    app.request(
        Request::builder()
            .method(Method::POST)
            .uri("/v1/jobs")
            .header("x-request-id", REQUEST_ID)
            .header("x-forwarded-for", unique_xff())
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    )
    .await
}

/// One box hint at the given coords, no label.
fn box_hint(x: u32, y: u32, w: u32, h: u32) -> Value {
    json!({"type": "box", "coords": [x, y, w, h]})
}

/// Assert the response is the PF-2008 hint rejection with
/// exactly one field error, and return the body for the
/// caller to assert the field/code on.
fn assert_hint_rejection(res: &common::TestResponse) -> Value {
    assert_eq!(res.status, StatusCode::BAD_REQUEST, "{}", res.text());
    let body = res.json();
    assert_eq!(body["code"], "PF-2008", "{}", res.text());
    assert_eq!(body["status"], 400, "{}", res.text());
    let errors = body["field_errors"]
        .as_array()
        .expect("field_errors is a list");
    assert_eq!(errors.len(), 1, "{}", res.text());
    body
}

#[tokio::test]
async fn hints_with_auto_mode_is_400_pf2008() {
    let app = hint_app().await;
    let (user_id, token) = authed_user(&app, "hint-auto").await;
    let upload_id = seed_upload(&app, user_id, Some((100, 100))).await;
    let res = post_job(
        &app,
        &token,
        json!({"upload_id": upload_id, "mode": "auto", "hints": [box_hint(0, 0, 10, 10)]}),
    )
    .await;
    let body = assert_hint_rejection(&res);
    assert_eq!(body["field_errors"][0]["field"], "hints");
    assert_eq!(
        body["field_errors"][0]["code"],
        "hints_not_allowed_for_mode"
    );
    // The rejection carries the quota headers like every
    // job-creating response (P1-052).
    assert!(res.headers.get("x-quota-images-remaining").is_some());
}

#[tokio::test]
async fn hints_with_metadata_only_mode_is_400_pf2008() {
    let app = hint_app().await;
    let (user_id, token) = authed_user(&app, "hint-meta").await;
    let upload_id = seed_upload(&app, user_id, Some((100, 100))).await;
    let res = post_job(
        &app,
        &token,
        json!({"upload_id": upload_id, "mode": "metadata_only", "hints": [box_hint(0, 0, 10, 10)]}),
    )
    .await;
    let body = assert_hint_rejection(&res);
    assert_eq!(body["field_errors"][0]["field"], "hints");
    assert_eq!(
        body["field_errors"][0]["code"],
        "hints_not_allowed_for_mode"
    );
}

#[tokio::test]
async fn hint_box_out_of_bounds_is_400_with_coords_field_error() {
    let app = hint_app().await;
    let (user_id, token) = authed_user(&app, "hint-oob").await;
    let upload_id = seed_upload(&app, user_id, Some((100, 100))).await;
    let res = post_job(
        &app,
        &token,
        json!({"upload_id": upload_id, "mode": "manual", "hints": [box_hint(90, 90, 20, 20)]}),
    )
    .await;
    let body = assert_hint_rejection(&res);
    assert_eq!(body["field_errors"][0]["field"], "hints[0].coords");
    assert_eq!(body["field_errors"][0]["code"], "box_out_of_bounds");
    assert_eq!(
        body["field_errors"][0]["message"],
        "box must lie inside the image"
    );
}

#[tokio::test]
async fn hint_label_too_long_is_400_with_label_field_error() {
    let app = hint_app().await;
    let (user_id, token) = authed_user(&app, "hint-label").await;
    let upload_id = seed_upload(&app, user_id, Some((100, 100))).await;
    let res = post_job(
        &app,
        &token,
        json!({"upload_id": upload_id, "mode": "manual", "hints": [{"type": "box", "coords": [0, 0, 10, 10], "label": "x".repeat(129)}]}),
    )
    .await;
    let body = assert_hint_rejection(&res);
    assert_eq!(body["field_errors"][0]["field"], "hints[0].label");
    assert_eq!(body["field_errors"][0]["code"], "label_too_long");
}

#[tokio::test]
async fn too_many_hints_is_400_with_hints_field_error() {
    let app = hint_app().await;
    let (user_id, token) = authed_user(&app, "hint-many").await;
    let upload_id = seed_upload(&app, user_id, Some((100, 100))).await;
    let hints: Vec<Value> = (0..51).map(|i| box_hint(i % 10, 0, 1, 1)).collect();
    let res = post_job(
        &app,
        &token,
        json!({"upload_id": upload_id, "mode": "manual", "hints": hints}),
    )
    .await;
    let body = assert_hint_rejection(&res);
    assert_eq!(body["field_errors"][0]["field"], "hints");
    assert_eq!(body["field_errors"][0]["code"], "too_many_hints");
}

#[tokio::test]
async fn valid_hints_reach_stub() {
    let app = hint_app().await;
    let (user_id, token) = authed_user(&app, "hint-valid").await;
    let upload_id = seed_upload(&app, user_id, Some((100, 100))).await;
    app.seed_attestation(user_id, upload_id).await;
    let res = post_job(
        &app,
        &token,
        json!({"upload_id": upload_id, "mode": "manual", "hints": [box_hint(10, 10, 20, 20)]}),
    )
    .await;
    assert_eq!(res.status, StatusCode::NOT_IMPLEMENTED, "{}", res.text());
    assert_eq!(res.json()["code"], "PF-5004", "{}", res.text());
    assert!(res.headers.get("x-quota-images-remaining").is_some());
}

#[tokio::test]
async fn hints_without_probed_dims_are_not_rejected() {
    let app = hint_app().await;
    let (user_id, token) = authed_user(&app, "hint-nodims").await;
    let upload_id = seed_upload(&app, user_id, None).await;
    app.seed_attestation(user_id, upload_id).await;
    let res = post_job(
        &app,
        &token,
        json!({"upload_id": upload_id, "mode": "manual", "hints": [box_hint(0, 0, 10, 10)]}),
    )
    .await;
    assert_eq!(res.status, StatusCode::NOT_IMPLEMENTED, "{}", res.text());
}

#[tokio::test]
async fn unknown_hint_type_is_422_pf2002() {
    let app = hint_app().await;
    let (user_id, token) = authed_user(&app, "hint-unktype").await;
    let upload_id = seed_upload(&app, user_id, Some((100, 100))).await;
    let res = post_job(
        &app,
        &token,
        json!({"upload_id": upload_id, "mode": "manual", "hints": [{"type": "circle", "coords": [0, 0, 10]}]}),
    )
    .await;
    assert_eq!(
        res.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        res.text()
    );
    assert_eq!(res.json()["code"], "PF-2002", "{}", res.text());
}
