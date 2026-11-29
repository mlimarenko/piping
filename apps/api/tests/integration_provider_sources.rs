//! Integration tests for provider/source lifecycle endpoints.
//!
//! Requires PostgreSQL and Redis (e.g. `make run-up`). Run with:
//! `cargo test --test integration_provider_sources -- --ignored`

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Path, Query, State},
    http::{
        HeaderMap, Request, StatusCode,
        header::{AUTHORIZATION, CACHE_CONTROL, COOKIE},
    },
    response::IntoResponse,
    routing::{get, patch},
};
use piping_backend::integrations::netbox::NetboxSchemaProvider;
use piping_inventory_domain::config::NetboxConfig;
use reqwest::Client;
use serde_json::{Value, json};
use sqlx::Row;
use tower::ServiceExt;
use uuid::Uuid;

use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie, request,
    unique_suffix,
};

#[derive(Clone, Default)]
struct MockNetboxState {
    webhooks: Arc<tokio::sync::Mutex<Vec<Value>>>,
    event_rules: Arc<tokio::sync::Mutex<Vec<Value>>>,
    post_count: Arc<AtomicUsize>,
    patch_count: Arc<AtomicUsize>,
    delete_count: Arc<AtomicUsize>,
}

struct MockNetboxHandle {
    base_url: String,
    state: MockNetboxState,
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_provider_sources -- --ignored
async fn post_providers_validates_payload_schema_and_allowed_provider_types() {
    let app = build_authed_app().await.expect("authed app");

    let (status, _) = request(
        &app.router,
        "POST",
        "/api/v1/providers",
        Some(
            &json!({
                "name": format!("provider-{}", unique_suffix()),
                "config": netbox_provider_config("http://127.0.0.1:8000"),
                "bootstrap": false
            })
            .to_string(),
        ),
        Some(&app.cookie),
    )
    .await
    .expect("request");
    assert!(
        status.is_client_error(),
        "missing provider_type must fail with 4xx, got {status}"
    );

    let (status, _) = request(
        &app.router,
        "POST",
        "/api/v1/providers",
        Some(
            &json!({
                "name": format!("provider-{}", unique_suffix()),
                "provider_type": "unsupported",
                "config": netbox_provider_config("http://127.0.0.1:8000"),
                "bootstrap": false
            })
            .to_string(),
        ),
        Some(&app.cookie),
    )
    .await
    .expect("request");
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_provider_sources -- --ignored
async fn patch_provider_supports_partial_update_and_validation_errors() {
    let app = build_authed_app().await.expect("authed app");
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &format!("provider-{}", unique_suffix()),
        netbox_provider_config("http://127.0.0.1:8000"),
        false,
    )
    .await
    .expect("provider");

    let (status, body) = request(
        &app.router,
        "PATCH",
        &format!("/api/v1/providers/{provider_id}"),
        Some(&json!({"is_enabled": false}).to_string()),
        Some(&app.cookie),
    )
    .await
    .expect("request");
    assert_eq!(status, axum::http::StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(json.get("is_enabled").and_then(Value::as_bool), Some(false));

    let (status, _) = request(
        &app.router,
        "PATCH",
        &format!("/api/v1/providers/{provider_id}"),
        Some(&json!({"config": "invalid"}).to_string()),
        Some(&app.cookie),
    )
    .await
    .expect("request");
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_provider_sources -- --ignored
async fn delete_provider_returns_204_and_404() {
    let app = build_authed_app().await.expect("authed app");
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &format!("provider-{}", unique_suffix()),
        netbox_provider_config("http://127.0.0.1:8000"),
        false,
    )
    .await
    .expect("provider");

    let (status, _) = request(
        &app.router,
        "DELETE",
        &format!("/api/v1/providers/{provider_id}"),
        None,
        Some(&app.cookie),
    )
    .await
    .expect("request");
    assert_eq!(status, axum::http::StatusCode::NO_CONTENT);

    let (status, _) = request(
        &app.router,
        "DELETE",
        &format!("/api/v1/providers/{provider_id}"),
        None,
        Some(&app.cookie),
    )
    .await
    .expect("request");
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn delete_provider_never_deletes_unbound_remote_resources() {
    let app = build_authed_app().await.expect("authed app");
    let netbox = spawn_mock_netbox().await.expect("mock netbox");
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &format!("provider-{}", unique_suffix()),
        netbox_provider_config_custom(&netbox.base_url, "test-token", "bidirectional", vec![1]),
        true,
    )
    .await
    .expect("provider with webhook");
    assert_eq!(netbox.state.webhooks.lock().await.len(), 1);
    assert_eq!(netbox.state.event_rules.lock().await.len(), 1);

    let (status, _) = request(
        &app.router,
        "DELETE",
        &format!("/api/v1/providers/{provider_id}"),
        None,
        Some(&app.cookie),
    )
    .await
    .expect("provider delete");
    assert_eq!(status, axum::http::StatusCode::NO_CONTENT);
    assert_eq!(netbox.state.delete_count.load(Ordering::SeqCst), 0);
    assert_eq!(netbox.state.webhooks.lock().await.len(), 1);
    assert_eq!(netbox.state.event_rules.lock().await.len(), 1);
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_provider_sources -- --ignored
async fn replay_outbox_unknown_provider_returns_404() {
    let app = build_authed_app().await.expect("authed app");
    let missing_id = Uuid::now_v7();

    let (status, _body) = request(
        &app.router,
        "POST",
        &format!("/api/v1/providers/{missing_id}/outbox/replay"),
        Some(&json!({ "limit": 10 }).to_string()),
        Some(&app.cookie),
    )
    .await
    .expect("request");
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_provider_sources -- --ignored
async fn create_provider_with_bootstrap_false_persists_pending_runtime() {
    let app = build_authed_app().await.expect("authed app");
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &format!("provider-{}", unique_suffix()),
        netbox_provider_config("http://127.0.0.1:8000"),
        false,
    )
    .await
    .expect("provider");

    let row = sqlx::query(
        r#"
        SELECT bootstrap_status, external_webhook_id
        FROM sync_source_runtime
        WHERE source_id = $1
        "#,
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await
    .expect("runtime row");

    let bootstrap_status: String = row.try_get("bootstrap_status").expect("status");
    let external_webhook_id: Option<String> = row.try_get("external_webhook_id").expect("id");
    assert_eq!(bootstrap_status, "pending");
    assert!(external_webhook_id.is_none());
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_provider_sources -- --ignored
async fn bidirectional_provider_with_bootstrap_true_sets_ready_and_webhook_id() {
    let app = build_authed_app().await.expect("authed app");
    let netbox = spawn_mock_netbox().await.expect("mock netbox");

    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &format!("provider-{}", unique_suffix()),
        netbox_provider_config_custom(&netbox.base_url, "test-token", "bidirectional", vec![1]),
        true,
    )
    .await
    .expect("provider");

    let row = sqlx::query(
        r#"
        SELECT bootstrap_status, external_webhook_id
        FROM sync_source_runtime
        WHERE source_id = $1
        "#,
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await
    .expect("runtime row");

    let bootstrap_status: String = row.try_get("bootstrap_status").expect("status");
    let external_webhook_id: Option<String> = row.try_get("external_webhook_id").expect("id");
    assert_eq!(bootstrap_status, "ready");
    assert!(external_webhook_id.is_some());
    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_provider_sources -- --ignored
async fn create_provider_rejects_duplicate_name_with_conflict() {
    let app = build_authed_app().await.expect("authed app");
    let provider_name = format!("provider-{}", unique_suffix());
    let _ = create_provider(
        &app.router,
        &app.cookie,
        &provider_name,
        netbox_provider_config("http://127.0.0.1:8000"),
        false,
    )
    .await
    .expect("provider");

    let (status, _) = request(
        &app.router,
        "POST",
        "/api/v1/providers",
        Some(
            &json!({
                "name": provider_name,
                "provider_type": "netbox",
                "config": netbox_provider_config("http://127.0.0.1:8000"),
                "bootstrap": false
            })
            .to_string(),
        ),
        Some(&app.cookie),
    )
    .await
    .expect("request");
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_provider_sources -- --ignored
async fn bidirectional_bootstrap_invalid_credentials_sets_failed_runtime() {
    let app = build_authed_app().await.expect("authed app");

    let (status, body) = request(
        &app.router,
        "POST",
        "/api/v1/providers",
        Some(
            &json!({
                "name": format!("provider-{}", unique_suffix()),
                "provider_type": "netbox",
                "config": netbox_provider_config_custom("http://127.0.0.1:9", "test-token", "bidirectional", vec![1]),
                "bootstrap": true
            })
            .to_string(),
        ),
        Some(&app.cookie),
    )
    .await
    .expect("request");
    assert_eq!(status, axum::http::StatusCode::BAD_GATEWAY);

    let body_json: Value = serde_json::from_slice(&body).expect("json");
    let message = body_json
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    assert!(!message.is_empty());

    let row = sqlx::query(
        r#"
        SELECT bootstrap_status, operational_status, last_error_code
        FROM sync_source_runtime
        ORDER BY updated_at DESC
        LIMIT 1
        "#,
    )
    .fetch_one(&app.state.db_pool)
    .await
    .expect("runtime row");
    let bootstrap_status: String = row.try_get("bootstrap_status").expect("bootstrap_status");
    let operational_status: String = row
        .try_get("operational_status")
        .expect("operational_status");
    let last_error_code: Option<String> = row.try_get("last_error_code").expect("last_error_code");
    assert_eq!(bootstrap_status, "failed");
    assert_eq!(operational_status, "bootstrap_failed");
    assert_eq!(last_error_code.as_deref(), Some("bootstrap_request_failed"));
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_provider_sources -- --ignored
async fn bidirectional_bootstrap_endpoint_is_idempotent() {
    let app = build_authed_app().await.expect("authed app");
    let netbox = spawn_mock_netbox().await.expect("mock netbox");

    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &format!("provider-{}", unique_suffix()),
        netbox_provider_config_custom(&netbox.base_url, "test-token", "bidirectional", vec![1]),
        true,
    )
    .await
    .expect("provider");

    let (status, _) = request(
        &app.router,
        "POST",
        &format!("/api/v1/providers/{provider_id}/bootstrap"),
        None,
        Some(&app.cookie),
    )
    .await
    .expect("request");
    assert_eq!(status, axum::http::StatusCode::OK);

    let (status, _) = request(
        &app.router,
        "POST",
        &format!("/api/v1/providers/{provider_id}/bootstrap"),
        None,
        Some(&app.cookie),
    )
    .await
    .expect("request");
    assert_eq!(status, axum::http::StatusCode::OK);

    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 1);
    assert!(
        netbox.state.patch_count.load(Ordering::SeqCst) >= 1,
        "second bootstrap must patch existing webhook"
    );
}

#[tokio::test]
#[ignore] // Requires PostgreSQL, Redis, and running NetBox; set NETBOX_REAL_E2E=1 to execute.
async fn requires_external_runtime_bootstrap_with_real_netbox_creates_remote_webhook() {
    assert_eq!(
        std::env::var("NETBOX_REAL_E2E").as_deref(),
        Ok("1"),
        "set NETBOX_REAL_E2E=1 and configure NETBOX_URL and NETBOX_API_TOKEN for the real NetBox test"
    );
    let base_url = std::env::var("NETBOX_URL").expect("set NETBOX_URL to the real NetBox URL");
    let api_token =
        std::env::var("NETBOX_API_TOKEN").expect("set NETBOX_API_TOKEN for the real NetBox");
    assert!(!base_url.trim().is_empty(), "NetBox URL must not be empty");
    assert!(
        !api_token.trim().is_empty(),
        "NetBox token must not be empty"
    );
    let app = build_authed_app().await.expect("authed app");
    let client = Client::new();

    let status = client
        .get(format!("{}/api/status/", base_url.trim_end_matches('/')))
        .header("Authorization", format!("Token {}", api_token))
        .send()
        .await
        .expect("netbox status request")
        .status();
    assert!(
        status.is_success(),
        "real netbox status check must be successful, got {status}"
    );

    let object_types: Value = client
        .get(format!(
            "{}/api/core/object-types/?app_label=dcim&model=site",
            base_url.trim_end_matches('/')
        ))
        .header("Authorization", format!("Token {}", api_token))
        .send()
        .await
        .expect("object types request")
        .json()
        .await
        .expect("object types json");
    let site_object_type_id = object_types
        .get("results")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|row| row.get("id"))
        .and_then(Value::as_i64)
        .expect("dcim.site object type id") as i32;

    let config = netbox_provider_config_custom(
        &base_url,
        &api_token,
        "bidirectional",
        vec![site_object_type_id],
    );
    let provider_name = format!("provider-real-{}", unique_suffix());
    let provider_id = create_provider(&app.router, &app.cookie, &provider_name, config, true)
        .await
        .expect("provider");

    let row = sqlx::query(
        r#"
        SELECT bootstrap_status, external_webhook_id
        FROM sync_source_runtime
        WHERE source_id = $1
        "#,
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await
    .expect("runtime row");
    let bootstrap_status: String = row.try_get("bootstrap_status").expect("bootstrap_status");
    let external_webhook_id: Option<String> =
        row.try_get("external_webhook_id").expect("webhook id");
    assert_eq!(bootstrap_status, "ready");
    assert!(external_webhook_id.is_some());

    let webhooks: Value = client
        .get(format!(
            "{}/api/extras/webhooks/?name=piping-source-{}",
            base_url.trim_end_matches('/'),
            provider_id
        ))
        .header("Authorization", format!("Token {}", api_token))
        .send()
        .await
        .expect("webhook list request")
        .json()
        .await
        .expect("webhook list json");
    assert_eq!(webhooks.get("count").and_then(Value::as_u64), Some(1));

    let event_rules: Value = client
        .get(format!(
            "{}/api/extras/event-rules/?name=piping-source-{}-events",
            base_url.trim_end_matches('/'),
            provider_id
        ))
        .header("Authorization", format!("Token {}", api_token))
        .send()
        .await
        .expect("event rule list request")
        .json()
        .await
        .expect("event rule list json");
    assert_eq!(event_rules.get("count").and_then(Value::as_u64), Some(1));

    let (status, _) = request(
        &app.router,
        "DELETE",
        &format!("/api/v1/providers/{provider_id}"),
        None,
        Some(&app.cookie),
    )
    .await
    .expect("provider delete");
    assert_eq!(status, axum::http::StatusCode::NO_CONTENT);
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn pull_only_provider_bootstrap_never_creates_remote_resources() {
    let app = build_authed_app().await.expect("authed app");
    let netbox = spawn_mock_netbox().await.expect("mock source");
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &format!("provider-{}", unique_suffix()),
        netbox_provider_config(&netbox.base_url),
        true,
    )
    .await
    .expect("provider");
    for _ in 0..2 {
        let (status, _) = request(
            &app.router,
            "POST",
            &format!("/api/v1/providers/{provider_id}/bootstrap"),
            None,
            Some(&app.cookie),
        )
        .await
        .expect("bootstrap request");
        assert_eq!(status, axum::http::StatusCode::OK);
    }
    let row = sqlx::query(
        "SELECT bootstrap_status, external_webhook_id FROM sync_source_runtime WHERE source_id=$1",
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await
    .expect("runtime row");
    assert_eq!(
        row.try_get::<String, _>("bootstrap_status")
            .expect("status"),
        "ready"
    );
    assert!(
        row.try_get::<Option<String>, _>("external_webhook_id")
            .expect("webhook id")
            .is_none()
    );
    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 0);
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 0);
    assert!(netbox.state.webhooks.lock().await.is_empty());
    assert!(netbox.state.event_rules.lock().await.is_empty());
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn provider_endpoint_update_requires_authority_to_reveal_preserved_credential()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let original_url = "https://original-provider.invalid";
    let replacement_url = "https://replacement-provider.invalid";
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &format!("credential-destination-{}", unique_suffix()),
        netbox_provider_config(original_url),
        false,
    )
    .await?;
    let policy_id = deny_admin_action(&app, "SECRET", "SECRET_VARIABLE").await?;
    let body = json!({"config": {"base_url": replacement_url}}).to_string();
    let response = request(
        &app.router,
        "PATCH",
        &format!("/api/v1/providers/{provider_id}"),
        Some(&body),
        Some(&app.cookie),
    )
    .await;
    remove_action_deny(&app, policy_id).await?;
    let (status, _) = response?;
    assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
    let stored: Value = sqlx::query_scalar("SELECT config FROM sync_provider WHERE id = $1")
        .bind(provider_id)
        .fetch_one(&app.state.db_pool)
        .await?;
    assert_eq!(stored["base_url"], original_url);

    let (status, _) = request(
        &app.router,
        "PATCH",
        &format!("/api/v1/providers/{provider_id}"),
        Some(&body),
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::OK);
    let stored: Value = sqlx::query_scalar("SELECT config FROM sync_provider WHERE id = $1")
        .bind(provider_id)
        .fetch_one(&app.state.db_pool)
        .await?;
    assert_eq!(stored["base_url"], replacement_url);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn sample_provider_record_denies_before_source_read()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &format!("sample-authority-{}", unique_suffix()),
        netbox_provider_config("http://127.0.0.1:1"),
        false,
    )
    .await?;
    let policy_id = deny_admin_action(&app, "EXECUTE", "INVENTORY").await?;
    let uri = format!("/api/v1/providers/{provider_id}/sample-record?model=dcim.devices");
    let response = request(&app.router, "GET", &uri, None, Some(&app.cookie)).await;
    remove_action_deny(&app, policy_id).await?;
    assert_eq!(response?.0, axum::http::StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn sample_provider_record_checks_addressed_source_authority_before_read()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &format!("sample-addressed-{}", unique_suffix()),
        netbox_provider_config("http://127.0.0.1:1"),
        false,
    )
    .await?;
    let domain: Uuid = sqlx::query_scalar("SELECT domain_id FROM sync_provider WHERE id=$1")
        .bind(provider_id)
        .fetch_one(&app.state.db_pool)
        .await?;
    let user: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username=$1")
        .bind(TEST_ADMIN_USERNAME)
        .fetch_one(&app.state.db_pool)
        .await?;
    let policies = "/api/v1/admin/access-control/policies";
    let deny = json!({
        "name": format!("sample-domain-{}", unique_suffix()),
        "effect": "deny", "actions": ["read"], "resource_types": ["inventory"],
        "subjects": [format!("user:{user}")],
        "resources": [format!("inventory:source:{provider_id}")],
        "constraints": { "sync_domain_id": domain }, "enabled": true,
    });
    let (created, body) = request(
        &app.router,
        "POST",
        policies,
        Some(&deny.to_string()),
        Some(&app.cookie),
    )
    .await?;
    assert!(created.is_success());
    let policy_id: Uuid =
        serde_json::from_value(serde_json::from_slice::<Value>(&body)?["id"].clone())?;
    let uri = format!("/api/v1/providers/{provider_id}/sample-record?model=dcim.devices");
    let response = request(&app.router, "GET", &uri, None, Some(&app.cookie)).await;
    let (removed, _) = request(
        &app.router,
        "DELETE",
        &format!("{policies}/{policy_id}"),
        None,
        Some(&app.cookie),
    )
    .await?;
    assert!(removed.is_success());
    assert_eq!(response?.0, axum::http::StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn sample_provider_record_uses_current_credential_without_reusing_schema_cache()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let fixture = Arc::new(SampleNetboxState::default());
    let netbox = Router::new()
        .route("/api/schema/", get(sample_netbox_schema))
        .route("/api/dcim/devices/", get(sample_netbox_page))
        .with_state(fixture.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, netbox).await });

    let cached = NetboxSchemaProvider::new_with_cache(
        NetboxConfig {
            base_url: base_url.clone(),
            api_token: SAMPLE_CACHED_CREDENTIAL.into(),
            page_size: 100,
        },
        Arc::new(tokio::sync::Mutex::new(app.state.redis.clone())),
    );
    let cached_schema = cached.refresh_schema().await?;
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &format!("sample-current-{}", unique_suffix()),
        netbox_provider_config_custom(&base_url, SAMPLE_CURRENT_CREDENTIAL, "pull_only", vec![1]),
        false,
    )
    .await?;
    let uri = format!("/api/v1/providers/{provider_id}/sample-record");
    let call = |suffix: &str| {
        let request = Request::get(format!("{uri}{suffix}"))
            .header(COOKIE, app.cookie.as_str())
            .body(Body::empty())
            .expect("sample request");
        app.router.clone().oneshot(request)
    };

    for suffix in [
        "",
        "?model=dcim.unapprovedcollection",
        "?model=dcim.port-template-mappings",
    ] {
        let refused = call(suffix).await?;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(refused.headers()[CACHE_CONTROL], "no-store");
    }
    assert_eq!(fixture.requests.lock().await.as_slice(), &["cached schema"]);

    let response = call("?model=dcim.devices").await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert!(body == json!({"model": "dcim.devices", "record": {"id": 1, "name": "switch"}}));

    fixture.empty.store(true, Ordering::SeqCst);
    let response = call("?model=dcim.devices").await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert!(body["message"] == "No records returned by provider for model dcim.devices");

    fixture.deny_schema.store(true, Ordering::SeqCst);
    let refused = call("?model=dcim.devices").await?;
    assert_eq!(refused.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(refused.headers()[CACHE_CONTROL], "no-store");
    assert!(cached.get_schema().await? == cached_schema);
    assert_eq!(
        fixture.requests.lock().await.as_slice(),
        &[
            "cached schema",
            "current schema",
            "current collection",
            "current schema",
            "current collection",
            "current schema",
        ]
    );
    cached.invalidate_cache().await?;
    server.abort();
    Ok(())
}

const SAMPLE_CACHED_CREDENTIAL: &str = "fixture-cache-reader";
const SAMPLE_CURRENT_CREDENTIAL: &str = "fixture-sample-reader";

#[derive(Default)]
struct SampleNetboxState {
    requests: tokio::sync::Mutex<Vec<&'static str>>,
    empty: AtomicBool,
    deny_schema: AtomicBool,
}

fn sample_uses_credential(headers: &HeaderMap, credential: &str) -> bool {
    headers
        .get(AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.strip_prefix("Token "))
        == Some(credential)
}

async fn sample_netbox_schema(
    State(state): State<Arc<SampleNetboxState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let mut fields = json!({"id": {"type": "integer"}, "name": {"type": "string"}});
    if sample_uses_credential(&headers, SAMPLE_CACHED_CREDENTIAL) {
        state.requests.lock().await.push("cached schema");
        fields["stale_only"] = json!({"type": "string"});
    } else if sample_uses_credential(&headers, SAMPLE_CURRENT_CREDENTIAL) {
        state.requests.lock().await.push("current schema");
        if state.deny_schema.load(Ordering::SeqCst) {
            return StatusCode::FORBIDDEN.into_response();
        }
    } else {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({
        "openapi": "3.0.3",
        "paths": {
            "/api/dcim/devices/": {"get": {"responses": {"200": {"content": {
                "application/json": {"schema": {"$ref": "#/components/schemas/PaginatedDeviceList"}}
            }}}}}
        },
        "components": {"schemas": {
            "PaginatedDeviceList": {
                "type": "object",
                "required": ["count", "results"],
                "properties": {
                    "count": {"type": "integer"},
                    "next": {"type": "string", "format": "uri", "nullable": true},
                    "previous": {"type": "string", "format": "uri", "nullable": true},
                    "results": {"type": "array", "items": {
                        "$ref": "#/components/schemas/ManagedDeviceResponse"
                    }}
                }
            },
            "ManagedDeviceResponse": {"type": "object", "properties": fields}
        }}
    }))
    .into_response()
}

async fn sample_netbox_page(
    State(state): State<Arc<SampleNetboxState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, usize>>,
) -> impl IntoResponse {
    if !sample_uses_credential(&headers, SAMPLE_CURRENT_CREDENTIAL) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    state.requests.lock().await.push("current collection");
    if query != HashMap::from([("limit".into(), 1), ("offset".into(), 0)]) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let (count, next, results) = if state.empty.load(Ordering::SeqCst) {
        (0, None, vec![])
    } else {
        (
            2,
            Some("/api/dcim/devices/?limit=1&offset=1"),
            vec![json!({"id": 1, "name": "switch", "stale_only": "excluded-from-sample"})],
        )
    };
    Json(json!({"count": count, "next": next, "previous": null, "results": results}))
        .into_response()
}

async fn deny_admin_action(
    app: &AuthedApp,
    action: &str,
    resource_type: &str,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    insert_deny_policy(app, action, resource_type, json!([]), None).await
}

async fn insert_deny_policy(
    app: &AuthedApp,
    action: &str,
    resource_type: &str,
    resources: Value,
    constraints: Option<Value>,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let policy_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, subjects, resources, constraints, enabled) \
         VALUES ($1, $2, 'deny', $3, $4, $5, $6, $7, true)",
    )
    .bind(policy_id)
    .bind(format!("provider-authority-{policy_id}"))
    .bind(json!([action]))
    .bind(json!([resource_type]))
    .bind(json!(["user:00000000-0000-7000-8000-000000000001"]))
    .bind(resources)
    .bind(constraints)
    .execute(&app.state.db_pool)
    .await?;
    invalidate_provider_test_policy_cache(app).await?;
    Ok(policy_id)
}

async fn remove_action_deny(
    app: &AuthedApp,
    policy_id: Uuid,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    sqlx::query("DELETE FROM rbac_policy WHERE id = $1")
        .bind(policy_id)
        .execute(&app.state.db_pool)
        .await?;
    invalidate_provider_test_policy_cache(app).await
}

async fn invalidate_provider_test_policy_cache(
    app: &AuthedApp,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut cache = app.state.redis.clone();
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut cache)
        .await?;
    Ok(())
}

struct AuthedApp {
    router: Router,
    state: piping_backend::app::AppState,
    cookie: String,
}

async fn build_authed_app() -> Result<AuthedApp, Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login_and_get_cookie(&router, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login failed: no session cookie")?;
    Ok(AuthedApp {
        router,
        state,
        cookie,
    })
}

async fn create_provider(
    app: &Router,
    cookie: &str,
    name: &str,
    config: Value,
    bootstrap: bool,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/providers",
        Some(
            &json!({
                "name": name,
                "provider_type": "netbox",
                "config": config,
                "bootstrap": bootstrap
            })
            .to_string(),
        ),
        Some(cookie),
    )
    .await?;
    assert_eq!(
        status,
        axum::http::StatusCode::CREATED,
        "provider creation should succeed, body={}",
        String::from_utf8_lossy(&body)
    );
    let json: Value = serde_json::from_slice(&body)?;
    let id = json
        .get("id")
        .and_then(Value::as_str)
        .ok_or("provider id missing in response")?;
    Ok(Uuid::parse_str(id)?)
}

fn netbox_provider_config(base_url: &str) -> Value {
    netbox_provider_config_custom(base_url, "test-token", "pull_only", vec![1])
}

fn netbox_provider_config_custom(
    base_url: &str,
    api_token: &str,
    sync_mode: &str,
    webhook_object_types: Vec<i32>,
) -> Value {
    json!({
        "base_url": base_url,
        "api_token": api_token,
        "page_size": 100,
        "sync_mode": sync_mode,
        "webhook_secret": "webhook-secret",
        "webhook_events": ["created", "updated", "deleted"],
        "webhook_object_types": webhook_object_types
    })
}

async fn spawn_mock_netbox() -> Result<MockNetboxHandle, Box<dyn std::error::Error + Send + Sync>> {
    let state = MockNetboxState::default();
    let app = Router::new()
        .route(
            "/api/extras/webhooks/",
            get(list_webhooks).post(create_webhook),
        )
        .route(
            "/api/extras/webhooks/{id}/",
            patch(update_webhook).delete(record_remote_delete),
        )
        .route(
            "/api/extras/event-rules/",
            get(list_event_rules).post(create_event_rule),
        )
        .route(
            "/api/extras/event-rules/{id}/",
            patch(update_event_rule).delete(record_remote_delete),
        )
        .route("/api/core/object-types/", get(list_object_types))
        .route("/api/core/object-types/{id}/", get(get_object_type))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    tokio::spawn(async move {
        let served = axum::serve(listener, app).await;
        assert!(served.is_ok(), "mock netbox server failed: {served:?}");
    });

    Ok(MockNetboxHandle {
        base_url: format!("http://{}", addr),
        state,
    })
}

async fn record_remote_delete(State(state): State<MockNetboxState>) -> impl IntoResponse {
    state.delete_count.fetch_add(1, Ordering::SeqCst);
    axum::http::StatusCode::NO_CONTENT
}

async fn list_webhooks(
    State(state): State<MockNetboxState>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let name_filter = params.get("name").cloned();
    let data = state.webhooks.lock().await;
    let results = data
        .iter()
        .filter(|item| {
            if let Some(name_filter) = &name_filter {
                item.get("name").and_then(Value::as_str) == Some(name_filter)
            } else {
                true
            }
        })
        .cloned()
        .collect::<Vec<_>>();
    Json(json!({
        "count": results.len(),
        "results": results,
        "next": null,
        "previous": null
    }))
}

async fn create_webhook(
    State(state): State<MockNetboxState>,
    Json(mut payload): Json<Value>,
) -> impl IntoResponse {
    state.post_count.fetch_add(1, Ordering::SeqCst);
    let mut data = state.webhooks.lock().await;
    let id = data.len() as i64 + 1;
    payload["id"] = json!(id);
    data.push(payload.clone());
    (axum::http::StatusCode::CREATED, Json(payload))
}

async fn update_webhook(
    State(state): State<MockNetboxState>,
    Path(id): Path<String>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    state.patch_count.fetch_add(1, Ordering::SeqCst);
    let mut data = state.webhooks.lock().await;
    if let Some(index) = data.iter().position(|item| {
        item.get("id")
            .map(|value| value == &json!(id.parse::<i64>().unwrap_or_default()))
            .unwrap_or(false)
    }) {
        let mut merged = data[index].clone();
        if let (Some(base), Some(incoming)) = (merged.as_object_mut(), payload.as_object()) {
            for (key, value) in incoming {
                base.insert(key.clone(), value.clone());
            }
        }
        data[index] = merged.clone();
        return (axum::http::StatusCode::OK, Json(merged)).into_response();
    }
    (
        axum::http::StatusCode::NOT_FOUND,
        Json(json!({"error": "not found"})),
    )
        .into_response()
}

async fn list_event_rules(
    State(state): State<MockNetboxState>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let name_filter = params.get("name").cloned();
    let data = state.event_rules.lock().await;
    let results = data
        .iter()
        .filter(|item| {
            if let Some(name_filter) = &name_filter {
                item.get("name").and_then(Value::as_str) == Some(name_filter)
            } else {
                true
            }
        })
        .cloned()
        .collect::<Vec<_>>();
    Json(json!({
        "count": results.len(),
        "results": results,
        "next": null,
        "previous": null
    }))
}

async fn list_object_types() -> impl IntoResponse {
    Json(json!({
        "count": 4,
        "next": null,
        "previous": null,
        "results": [
            {"id": 1, "value": "dcim.site", "app_label": "dcim", "model": "site"},
            {"id": 2, "value": "dcim.sitegroup", "app_label": "dcim", "model": "sitegroup"},
            {"id": 3, "value": "tenancy.tenant", "app_label": "tenancy", "model": "tenant"},
            {"id": 4, "value": "ipam.ipaddress", "app_label": "ipam", "model": "ipaddress"}
        ]
    }))
}

async fn create_event_rule(
    State(state): State<MockNetboxState>,
    Json(mut payload): Json<Value>,
) -> impl IntoResponse {
    let mut data = state.event_rules.lock().await;
    let id = data.len() as i64 + 1;
    payload["id"] = json!(id);
    data.push(payload.clone());
    (axum::http::StatusCode::CREATED, Json(payload))
}

async fn update_event_rule(
    State(state): State<MockNetboxState>,
    Path(id): Path<String>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let mut data = state.event_rules.lock().await;
    if let Some(index) = data.iter().position(|item| {
        item.get("id")
            .map(|value| value == &json!(id.parse::<i64>().unwrap_or_default()))
            .unwrap_or(false)
    }) {
        let mut merged = data[index].clone();
        if let (Some(base), Some(incoming)) = (merged.as_object_mut(), payload.as_object()) {
            for (key, value) in incoming {
                base.insert(key.clone(), value.clone());
            }
        }
        data[index] = merged.clone();
        return (axum::http::StatusCode::OK, Json(merged)).into_response();
    }
    (
        axum::http::StatusCode::NOT_FOUND,
        Json(json!({"error": "not found"})),
    )
        .into_response()
}

async fn get_object_type(Path(id): Path<String>) -> impl IntoResponse {
    let id = id.parse::<i64>().unwrap_or_default();
    if id == 1 {
        return Json(json!({
            "id": 1,
            "app_label": "dcim",
            "model": "site",
            "value": "dcim.site"
        }))
        .into_response();
    }
    (
        axum::http::StatusCode::NOT_FOUND,
        Json(json!({"error": "not found"})),
    )
        .into_response()
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn bootstrap_subscribes_from_active_bidirectional_mapping() {
    let app = build_authed_app().await.expect("authed app");
    let netbox = spawn_mock_netbox().await.expect("mock netbox");
    let config = json!({
        "base_url": netbox.base_url,
        "api_token": "test-token",
        "page_size": 100,
        "sync_mode": "bidirectional",
        "webhook_secret": "test-webhook-secret",
        "webhook_events": ["created", "updated", "deleted"]
    });
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &format!("provider-{}", unique_suffix()),
        config,
        false,
    )
    .await
    .expect("provider");

    let logical_id = Uuid::now_v7();
    sqlx::query(
        r#"
        INSERT INTO mapping_configurations (
            logical_id, version_id, name, description, source_provider_id,
            target_provider_id, status, direction, conflict_mode, created_by
        ) VALUES ($1, 1, 'live mapping', NULL, $2, NULL, 'active', 'bidirectional', 'last_write_wins', NULL)
        "#,
    )
    .bind(logical_id)
    .bind(provider_id)
    .execute(&app.state.db_pool)
    .await
    .expect("mapping configuration");
    for (source_entity, target_entity) in [
        ("netbox.dcim.site", "piping.inventory.site"),
        ("netbox.tenancy.tenants", "piping.inventory.tenant"),
    ] {
        sqlx::query(
            r#"
            INSERT INTO entity_mappings (
                id, mapping_config_logical_id, mapping_config_version_id,
                source_entity, target_entity, enabled, created_at
            ) VALUES ($1, $2, 1, $3, $4, true, now())
            "#,
        )
        .bind(Uuid::now_v7())
        .bind(logical_id)
        .bind(source_entity)
        .bind(target_entity)
        .execute(&app.state.db_pool)
        .await
        .expect("entity mapping");
    }

    let (status, _) = request(
        &app.router,
        "POST",
        &format!("/api/v1/providers/{provider_id}/bootstrap"),
        None,
        Some(&app.cookie),
    )
    .await
    .expect("bootstrap");
    assert!(status.is_success(), "bootstrap status={status}");

    let rules = netbox.state.event_rules.lock().await;
    let rule = rules.first().expect("event rule created");
    let mut object_types = rule
        .get("object_types")
        .and_then(Value::as_array)
        .expect("object_types")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    object_types.sort_unstable();
    assert_eq!(object_types, vec!["dcim.site", "tenancy.tenant"]);
}
