//! Guards on unauthenticated local sign-in (`POST /api/v1/auth/login`).
//!
//! Three properties are pinned here, all through the real router:
//!
//! - the route accepts a small body only, so an oversized payload is refused
//!   while it is buffered — before any password hash or sign-in audit write;
//! - attempts are bounded, so a repeated wrong password stops being checked at
//!   all instead of being verified until it succeeds;
//! - every credential failure answers identically, so the endpoint cannot be
//!   used to discover which identifiers exist or what state their accounts are
//!   in.
//!
//! The throttle assertions deliberately use a small, bounded number of wrong
//! attempts against a test-created account — the point is the refusal, not a
//! brute-force run.
//!
//! Requires PostgreSQL and Redis. Run with:
//! `cargo test --test integration_auth_login_guard -- --ignored`

mod common;

use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie, request,
    unique_suffix,
};
use serde_json::{Value, json};

const LOGIN_PATH: &str = "/api/v1/auth/login";

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn login_body(identifier: &str, password: &str) -> String {
    json!({ "identifier": identifier, "password": password }).to_string()
}

async fn login_status(
    app: &axum::Router,
    identifier: &str,
    password: &str,
) -> Result<(StatusCode, Value), Box<dyn std::error::Error + Send + Sync>> {
    let body = login_body(identifier, password);
    let (status, response) = request(app, "POST", LOGIN_PATH, Some(&body), None).await?;
    let payload: Value = serde_json::from_slice(&response).unwrap_or(Value::Null);
    Ok((status, payload))
}

/// Creates a local user through the admin API and returns (id, username, password).
async fn seed_local_user(
    app: &axum::Router,
    admin_cookie: &str,
    status: &str,
) -> Result<(String, String, String), Box<dyn std::error::Error + Send + Sync>> {
    let username = format!("login-guard-{}", unique_suffix());
    let password = format!("Login-Guard-{}-1!", unique_suffix());
    let body = json!({
        "username": username,
        "email": format!("{username}@test.local"),
        "status": status,
        "auth_source": "local",
        "credential": { "mode": "manual", "password": password },
    })
    .to_string();
    let (created, response) = request(
        app,
        "POST",
        "/api/v1/admin/access-control/users",
        Some(&body),
        Some(admin_cookie),
    )
    .await?;
    assert_eq!(
        created,
        StatusCode::OK,
        "seed user: {}",
        String::from_utf8_lossy(&response)
    );
    let payload: Value = serde_json::from_slice(&response)?;
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .ok_or("created user has no id")?
        .to_string();
    Ok((id, username, password))
}

// ---------------------------------------------------------------------------
// Request body bound
// ---------------------------------------------------------------------------

/// A body over the route's limit must be refused as an oversized payload, and
/// the refusal must land before the handler: the request below carries valid
/// administrator credentials, so a handler that ran would answer `200` and open
/// a session (and with it a password hash and a sign-in audit row).
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn an_oversized_login_body_is_refused_before_the_credential_check() -> TestResult {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state);

    let oversized = json!({
        "identifier": TEST_ADMIN_USERNAME,
        "password": TEST_ADMIN_PASSWORD,
        "padding": "x".repeat(17 * 1024),
    })
    .to_string();
    let (status, response) = request(&app, "POST", LOGIN_PATH, Some(&oversized), None).await?;

    assert_eq!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "an oversized body must be rejected as too large, not validated: {}",
        String::from_utf8_lossy(&response)
    );
    let payload: Value = serde_json::from_slice(&response)?;
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("PAYLOAD_TOO_LARGE"),
        "the refusal must be an oversized-payload answer, not a credentials answer"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn missing_credentials_are_throttled_before_signin_audit_writes() -> TestResult {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state);
    let identifier = format!("empty-password-{}", unique_suffix());
    for _ in 0..piping_backend::api::rest::routes::login_throttle::ACCOUNT_ATTEMPT_LIMIT {
        let (status, _) = login_status(&app, &identifier, "").await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (status, _) = login_status(&app, &identifier, "").await?;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    Ok(())
}

// ---------------------------------------------------------------------------
// Throttle
// ---------------------------------------------------------------------------

/// After the account's attempt window is spent, even the correct password is
/// refused, and the refusal is the same for every caller of that identifier.
/// A different account keeps signing in: the bound is per account, not a
/// global lockout.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn repeated_failures_stop_further_password_checks_for_the_account() -> TestResult {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state);
    let admin_cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login")?;
    let (user_id, username, password) = seed_local_user(&app, &admin_cookie, "active").await?;

    // One attempt window of wrong passwords: each is a normal credential
    // refusal, and none of them is a guess run beyond the account's own bound.
    for attempt in 1..=piping_backend::api::rest::routes::login_throttle::ACCOUNT_ATTEMPT_LIMIT {
        let (status, payload) = login_status(&app, &username, "not-the-password").await?;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "wrong password attempt {attempt} must be a credential refusal: {payload}"
        );
    }

    let (throttled, payload) = login_status(&app, &username, &password).await?;
    assert_eq!(
        throttled,
        StatusCode::TOO_MANY_REQUESTS,
        "the correct password must not be checked once the account bound is spent: {payload}"
    );
    assert_eq!(
        payload.get("code").and_then(Value::as_str),
        Some("TOO_MANY_REQUESTS")
    );

    assert!(
        login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
            .await
            .is_some(),
        "one throttled account must not lock every other account out"
    );

    let _ = request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/access-control/users/{user_id}"),
        None,
        Some(&admin_cookie),
    )
    .await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Uniform credential failure
// ---------------------------------------------------------------------------

/// An unknown identifier, a disabled account and a correct password for a
/// disabled account answer with one indistinguishable credential refusal.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn every_local_credential_failure_answers_identically() -> TestResult {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state);
    let admin_cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login")?;
    let (unknown_status, unknown_payload) = login_status(
        &app,
        &format!("absent-{}@test.local", unique_suffix()),
        "not-the-password",
    )
    .await?;
    assert_eq!(unknown_status, StatusCode::UNAUTHORIZED);

    let (disabled_id, disabled_username, disabled_password) =
        seed_local_user(&app, &admin_cookie, "inactive").await?;
    let (disabled_status, disabled_payload) =
        login_status(&app, &disabled_username, &disabled_password).await?;

    assert_eq!(
        disabled_status, unknown_status,
        "a disabled account must not be distinguishable from an absent one"
    );
    assert_eq!(
        (
            disabled_payload.get("code"),
            disabled_payload.get("message")
        ),
        (unknown_payload.get("code"), unknown_payload.get("message")),
        "the refusal body must not describe the account state"
    );
    assert_eq!(
        unknown_payload.get("message").and_then(Value::as_str),
        Some("Invalid credentials")
    );

    let _ = request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/access-control/users/{disabled_id}"),
        None,
        Some(&admin_cookie),
    )
    .await;
    Ok(())
}
