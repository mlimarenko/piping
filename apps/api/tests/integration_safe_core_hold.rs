//! Durable outbound-deletion holds of the canonical safe-core port (PIP-465).
//!
//! A bound Site whose remote record still matches an acknowledged baseline gets a
//! local delete event. Canonical has no verified conditional-DELETE primitive, so
//! the sender must send nothing, persist one unresolved administrator decision and
//! dead-letter the event. The same durable hold covers a missing baseline and a
//! re-configured mapping.
//!
//! Requires PostgreSQL and Redis. Run with:
//! `cargo test --test integration_safe_core_hold -- --ignored --test-threads=1`

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State as AxumState};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::Utc;
use openssl::{hash::MessageDigest, pkey::PKey, sign::Signer};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;
use tower::ServiceExt;
use uuid::Uuid;

use piping_backend::app::AppState;
use piping_backend::contexts::sync::domain::{
    ConflictMode, EntityMapping, FieldMapping, InventoryEntity, MappingConfigDocument,
    MappingConfiguration, MappingConfigurationStatus, MappingDirection, MappingRef, MappingTarget,
    OutboundEvent, OutboundEventStatus,
};
use piping_backend::contexts::sync::infrastructure::persistence::MappingConfigurationRepository;

use common::{request, unique_suffix};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// One loopback token for the mock; an obvious placeholder, never a real secret.
const MOCK_TOKEN: &str = "synthetic-token";

// ---------------------------------------------------------------------------
// Synthetic NetBox endpoint
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MockNetboxState {
    sites: Arc<Mutex<BTreeMap<i64, Value>>>,
    patch_count: Arc<AtomicUsize>,
    delete_count: Arc<AtomicUsize>,
}

struct MockNetbox {
    base_url: String,
    state: MockNetboxState,
}

impl MockNetbox {
    fn write_count(&self) -> usize {
        self.state.patch_count.load(Ordering::SeqCst)
            + self.state.delete_count.load(Ordering::SeqCst)
    }
}

fn record_id(record: &Value) -> i64 {
    record
        .get("id")
        .and_then(Value::as_i64)
        .expect("mock record carries a numeric id")
}

async fn spawn_mock_netbox(site: Value) -> TestResult<MockNetbox> {
    let mut sites = BTreeMap::new();
    sites.insert(record_id(&site), site);
    let state = MockNetboxState {
        sites: Arc::new(Mutex::new(sites)),
        patch_count: Arc::new(AtomicUsize::new(0)),
        delete_count: Arc::new(AtomicUsize::new(0)),
    };
    let app = Router::new()
        .route("/api/schema/", get(mock_schema))
        .route("/dcim/sites/", get(mock_list_sites))
        .route(
            "/dcim/sites/{id}/",
            get(mock_get_site)
                .patch(mock_patch_site)
                .delete(mock_delete_site),
        )
        .route("/api/dcim/sites/", get(mock_list_sites))
        .route(
            "/api/dcim/sites/{id}/",
            get(mock_get_site)
                .patch(mock_patch_site)
                .delete(mock_delete_site),
        )
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        #[allow(
            clippy::expect_used,
            reason = "detached background task backing a test-only mock server; a serve failure has no caller left to propagate to, so panicking the task is the correct failure mode"
        )]
        axum::serve(listener, app).await.expect("serve mock netbox");
    });

    Ok(MockNetbox {
        base_url: format!("http://{addr}"),
        state,
    })
}

async fn mock_schema() -> impl IntoResponse {
    Json(json!({
        "openapi": "3.0.0",
        "paths": {
            "/api/dcim/sites/": {
                "get": {
                    "parameters": [
                        { "name": "limit", "in": "query", "schema": { "type": "integer" } },
                        { "name": "offset", "in": "query", "schema": { "type": "integer" } }
                    ],
                    "responses": {
                        "200": { "content": { "application/json": { "schema": { "$ref": "#/components/schemas/PaginatedSiteList" } } } }
                    }
                }
            },
            "/api/dcim/sites/{id}/": {
                "get": {
                    "responses": {
                        "200": { "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Site" } } } }
                    }
                },
                "patch": {
                    "requestBody": {
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/SiteRequest" } } }
                    },
                    "responses": {
                        "200": { "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Site" } } } }
                    }
                },
                "delete": { "responses": { "204": { "description": "No content" } } }
            }
        },
        "components": {
            "schemas": {
                "Site": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "integer" },
                        "name": { "type": "string" },
                        "slug": { "type": "string" }
                    }
                },
                "SiteRequest": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "slug": { "type": "string" }
                    }
                },
                "PaginatedSiteList": {
                    "type": "object",
                    "properties": {
                        "count": { "type": "integer" },
                        "results": { "type": "array", "items": { "$ref": "#/components/schemas/Site" } }
                    }
                }
            }
        }
    }))
}

fn paginated(values: &BTreeMap<i64, Value>) -> Json<Value> {
    let results: Vec<Value> = values.values().cloned().collect();
    Json(json!({
        "count": results.len(),
        "results": results,
        "next": null,
        "previous": null
    }))
}

async fn mock_list_sites(AxumState(state): AxumState<MockNetboxState>) -> impl IntoResponse {
    paginated(&*state.sites.lock().await)
}

async fn mock_get_site(
    AxumState(state): AxumState<MockNetboxState>,
    Path(id): Path<String>,
) -> Response {
    let id: i64 = id.parse().unwrap_or_default();
    match state.sites.lock().await.get(&id) {
        Some(record) => Json(record.clone()).into_response(),
        None => not_found("site"),
    }
}

async fn mock_patch_site(
    AxumState(state): AxumState<MockNetboxState>,
    Path(id): Path<String>,
    Json(payload): Json<Value>,
) -> Response {
    state.patch_count.fetch_add(1, Ordering::SeqCst);
    let target: i64 = id.parse().unwrap_or_default();
    let mut records = state.sites.lock().await;
    patched(records.get_mut(&target), &payload, "site")
}

fn patched(record: Option<&mut Value>, payload: &Value, label: &str) -> Response {
    let Some(record) = record else {
        return not_found(label);
    };
    if let (Some(base), Some(incoming)) = (record.as_object_mut(), payload.as_object()) {
        for (key, value) in incoming {
            base.insert(key.clone(), value.clone());
        }
    }
    Json(record.clone()).into_response()
}

async fn mock_delete_site(
    AxumState(state): AxumState<MockNetboxState>,
    Path(id): Path<String>,
) -> Response {
    state.delete_count.fetch_add(1, Ordering::SeqCst);
    let id: i64 = id.parse().unwrap_or_default();
    match state.sites.lock().await.remove(&id) {
        Some(_) => StatusCode::NO_CONTENT.into_response(),
        None => not_found("site"),
    }
}

fn not_found(label: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "detail": format!("{label} not found") })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Records, provider and mapping configuration
// ---------------------------------------------------------------------------

/// A complete-enough NetBox site serializer payload: required catalogue fields are
/// present with their empty encodings, nullable relations are explicit null.
fn site_record(id: i64, name: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "slug": name,
        "status": { "value": "active", "label": "Active" },
        "facility": "",
        "description": "",
        "physical_address": "",
        "shipping_address": "",
        "comments": "",
        "tenant": null,
        "time_zone": null,
        "tags": []
    })
}

async fn create_provider(
    app: &Router,
    cookie: &str,
    base_url: &str,
    secret: &str,
) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/providers",
        Some(
            &json!({
                "name": format!("safe-core-hold-{}", unique_suffix()),
                "provider_type": "netbox",
                "config": {
                    "base_url": base_url,
                    "api_token": MOCK_TOKEN,
                    "page_size": 100,
                    "sync_mode": "bidirectional",
                    "webhook_secret": secret
                },
                "bootstrap": false
            })
            .to_string(),
        ),
        Some(cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "provider creation");
    let body: Value = serde_json::from_slice(&body)?;
    Ok(Uuid::parse_str(
        body.get("id")
            .and_then(Value::as_str)
            .ok_or("provider id missing")?,
    )?)
}

/// One bidirectional local-inventory mapping for Site with an identity field
/// mapping for every catalogue field of that entity.
fn mapping_document(provider_id: Uuid) -> MappingConfigDocument {
    let logical_id = Uuid::now_v7();
    let mapping_id = Uuid::now_v7();
    let entity = InventoryEntity::Site;
    let entity_mappings = vec![EntityMapping {
        id: mapping_id,
        mapping_config_logical_id: logical_id,
        mapping_config_version_id: 1,
        source_entity: entity.source_key().to_string(),
        target_entity: entity.target_key(),
        enabled: true,
        created_at: Utc::now(),
    }];
    let field_mappings = entity
        .field_iter()
        .map(|field| {
            let name = field.name();
            FieldMapping {
                id: Uuid::now_v7(),
                entity_mapping_id: mapping_id,
                source_field: name.to_string(),
                target_field: name.to_string(),
                forward_transform_json: json!({ "op": "identity", "args": [{ "field": name }] }),
                reverse_transform_json: None,
                round_trip_critical: false,
                created_at: Utc::now(),
            }
        })
        .collect();

    MappingConfigDocument {
        absence_policy: Default::default(),
        selection: None,
        reference: MappingRef::new(logical_id, 1),
        name: format!("safe-core-hold-{}", unique_suffix()),
        description: None,
        source_provider_id: provider_id,
        source_domain_id: provider_id,
        target: MappingTarget::LocalInventory,
        status: MappingConfigurationStatus::Active,
        direction: MappingDirection::Bidirectional,
        conflict_mode: ConflictMode::SourceWins,
        created_by: None,
        created_at: Utc::now(),
        retired_at: None,
        entity_mappings,
        field_mappings,
    }
}

async fn seed_mapping(state: &AppState, document: &MappingConfigDocument) -> TestResult {
    let configuration = MappingConfiguration {
        absence_policy: Default::default(),
        selection: None,
        logical_id: document.reference.logical_id,
        version_id: document.reference.version_id,
        name: document.name.clone(),
        description: document.description.clone(),
        source_provider_id: document.source_provider_id,
        target: document.target.clone(),
        status: document.status,
        direction: document.direction,
        conflict_mode: document.conflict_mode,
        created_by: document.created_by,
        created_at: document.created_at,
        retired_at: document.retired_at,
    };
    state
        .repositories
        .sync_mapping_configurations
        .insert_new_version(
            &configuration,
            &document.entity_mappings,
            &document.field_mappings,
        )
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Signed inbound webhook (records the acknowledged baseline)
// ---------------------------------------------------------------------------

fn sign_payload(payload: &[u8], secret: &str) -> TestResult<String> {
    let key = PKey::hmac(secret.as_bytes())?;
    let mut signer = Signer::new(MessageDigest::sha512(), &key)?;
    signer.update(payload)?;
    let signature = signer.sign_to_vec()?;
    Ok(signature
        .iter()
        .map(|byte| format!("{:02x}", byte))
        .collect())
}

async fn send_signed_webhook(
    app: &Router,
    provider_id: Uuid,
    payload: &Value,
    secret: &str,
) -> TestResult<(StatusCode, Value)> {
    let body = payload.to_string();
    let signature = sign_payload(body.as_bytes(), secret)?;
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/v1/webhooks/netbox/{provider_id}"))
        .header("content-type", "application/json")
        .header("x-hook-signature", signature)
        .body(Body::from(body))?;
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

fn webhook_payload(event: &str, model: &str, id: i64, request_id: &str) -> Value {
    json!({
        "event": event,
        "timestamp": "2026-11-08T12:00:00Z",
        "object_type": model,
        "request": { "id": request_id },
        "data": { "id": id },
        "snapshots": {}
    })
}

// ---------------------------------------------------------------------------
// Local inventory and journal observations
// ---------------------------------------------------------------------------

async fn create_local_site(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/inventory/sites",
        Some(&json!({ "name": name, "status": "active" }).to_string()),
        Some(cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "local site creation");
    let body: Value = serde_json::from_slice(&body)?;
    Ok(Uuid::parse_str(
        body.get("id")
            .and_then(Value::as_str)
            .ok_or("site id missing")?,
    )?)
}

async fn site_row(pool: &PgPool, name: &str) -> TestResult<Option<(Uuid, String)>> {
    Ok(
        sqlx::query_as("SELECT id, name FROM dcim_site WHERE name = $1")
            .bind(name)
            .fetch_optional(pool)
            .await?,
    )
}

fn assert_applied(body: &Value, what: &str) {
    assert_eq!(
        body.get("status").and_then(Value::as_str),
        Some("applied"),
        "expected applied for {what}: {body}"
    );
}

/// Create one local Site from an authoritative remote record, so the inbound live
/// write also acknowledges the per-field baseline a later deletion decision needs.
async fn inbound_created_site(
    app: &Router,
    pool: &PgPool,
    provider_id: Uuid,
    external_id: i64,
    name: &str,
    secret: &str,
) -> TestResult<Uuid> {
    let (status, body) = send_signed_webhook(
        app,
        provider_id,
        &webhook_payload("created", "dcim.site", external_id, "safe-core-hold-create"),
        secret,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_applied(&body, "inbound create records the remote baseline");
    Ok(site_row(pool, name).await?.ok_or("inbound site")?.0)
}

/// Bind one native Site row to a remote identity without any live baseline.
async fn bind_without_baseline(
    pool: &PgPool,
    domain_id: Uuid,
    local_id: Uuid,
    external_id: &str,
) -> TestResult {
    sqlx::query(
        "INSERT INTO sync_inventory_binding (domain_id, source_entity, external_id, target_entity, local_id) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(domain_id)
    .bind(InventoryEntity::Site.source_key())
    .bind(external_id)
    .bind(InventoryEntity::Site.target_key())
    .bind(local_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Queue one local deletion signal pinned to the active mapping version.
async fn enqueue_local_delete(
    state: &AppState,
    transport_id: Uuid,
    local_id: Uuid,
    mapping_version: &str,
) -> TestResult {
    let event = OutboundEvent {
        id: Uuid::now_v7(),
        source_id: transport_id,
        resource_type: InventoryEntity::Site.source_key().to_string(),
        operation: "delete".into(),
        payload: json!({
            "local_id": local_id.to_string(),
            "mapping_version": mapping_version,
        }),
        status: OutboundEventStatus::Pending,
        attempts: 0,
        claim_id: None,
        claim_generation: 0,
        recovered: false,
        next_attempt_at: None,
        processed_at: None,
        correlation_id: None,
        last_error: None,
        created_at: Utc::now(),
    };
    state.services.outbound_service.enqueue(&event).await?;
    Ok(())
}

/// Queue one captured local deletion with the native preimage the outbound
/// owner requires before it may compare a remote baseline.
async fn enqueue_captured_delete(
    state: &AppState,
    transport_id: Uuid,
    local_id: Uuid,
    mapping_version: &str,
    external_id: &str,
) -> TestResult {
    let event = OutboundEvent {
        id: Uuid::now_v7(),
        source_id: transport_id,
        resource_type: InventoryEntity::Site.source_key().to_string(),
        operation: "delete".into(),
        payload: json!({
            "local_id": local_id.to_string(),
            "mapping_version": mapping_version,
            "captured_delete": {
                "external_id": external_id,
                "preimage": { "tenant_id": null, "status": "active" },
            },
        }),
        status: OutboundEventStatus::Pending,
        attempts: 0,
        claim_id: None,
        claim_generation: 0,
        recovered: false,
        next_attempt_at: None,
        processed_at: None,
        correlation_id: None,
        last_error: None,
        created_at: Utc::now(),
    };
    state.services.outbound_service.enqueue(&event).await?;
    Ok(())
}

async fn unresolved_conflict_reasons(pool: &PgPool, domain_id: Uuid) -> TestResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT reason FROM sync_live_conflict \
         WHERE domain_id = $1 AND resolved_at IS NULL ORDER BY reason",
    )
    .bind(domain_id)
    .fetch_all(pool)
    .await?)
}

async fn delete_event_status(pool: &PgPool, transport_id: Uuid) -> TestResult<String> {
    Ok(sqlx::query_scalar(
        "SELECT status FROM sync_outbound_event \
         WHERE source_id=$1 AND operation='delete' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(transport_id)
    .fetch_one(pool)
    .await?)
}

async fn live_lifecycle(pool: &PgPool, domain_id: Uuid, local_id: Uuid) -> TestResult<String> {
    Ok(sqlx::query_scalar(
        "SELECT lifecycle FROM sync_live_state WHERE domain_id=$1 AND local_id=$2",
    )
    .bind(domain_id)
    .bind(local_id)
    .fetch_one(pool)
    .await?)
}

async fn bound_locally(pool: &PgPool, domain_id: Uuid, local_id: Uuid) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_binding WHERE domain_id=$1 AND local_id=$2",
    )
    .bind(domain_id)
    .bind(local_id)
    .fetch_one(pool)
    .await?)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn outbound_delete_holds_when_the_conditional_capability_is_unproven() -> TestResult {
    // A baseline acknowledged from the remote record itself matches exactly, so
    // this exercises the final decision point rather than a divergence hold.
    let harness = isolated_app::harness("pip465_hold_cond", 20).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let app = harness.app.clone();
    let cookie = harness.cookie.clone();
    let suffix = unique_suffix();
    let secret = format!("safe-core-cond-{suffix}");
    let name = format!("cond-delete-{suffix}");
    let mock = spawn_mock_netbox(site_record(708, &name)).await?;
    let provider = create_provider(&app, &cookie, &mock.base_url, &secret).await?;
    let config = mapping_document(provider);
    seed_mapping(&state, &config).await?;
    let site = inbound_created_site(&app, &pool, provider, 708, &name, &secret).await?;

    enqueue_local_delete(&state, provider, site, &config.reference.to_wire()).await?;
    let processed = state.services.outbound_service.process_batch(10).await?;
    assert_eq!(processed, 1);
    assert_eq!(
        mock.state.delete_count.load(Ordering::SeqCst),
        0,
        "no automatic DELETE may run without a verified conditional capability"
    );
    assert_eq!(mock.write_count(), 0);
    assert_eq!(
        unresolved_conflict_reasons(&pool, provider).await?,
        vec!["conditional_delete_unavailable".to_string()]
    );
    assert_eq!(delete_event_status(&pool, provider).await?, "dead_letter");
    assert_eq!(
        bound_locally(&pool, provider, site).await?,
        1,
        "a held deletion keeps the exact domain-scoped binding"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn outbound_delete_without_a_baseline_records_a_durable_hold() -> TestResult {
    let harness = isolated_app::harness("pip465_hold_baseline", 21).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let app = harness.app.clone();
    let cookie = harness.cookie.clone();
    let suffix = unique_suffix();
    let secret = format!("safe-core-baseline-{suffix}");
    let mock = spawn_mock_netbox(site_record(703, "remote-only")).await?;
    let site = create_local_site(&app, &cookie, &format!("outbound-baseline-{suffix}")).await?;
    let provider = create_provider(&app, &cookie, &mock.base_url, &secret).await?;
    let config = mapping_document(provider);
    seed_mapping(&state, &config).await?;
    // The binding exists but no acknowledged baseline was ever recorded.
    bind_without_baseline(&pool, provider, site, "703").await?;
    // The native row is gone before its captured deletion is queued. The
    // inventory trigger records native provenance, so mark this fixture write
    // with the same origin the product writer uses on one transaction.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('piping.inventory_origin','native',true)")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM dcim_site WHERE id=$1")
        .bind(site)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    enqueue_captured_delete(&state, provider, site, &config.reference.to_wire(), "703").await?;
    let processed = state.services.outbound_service.process_batch(10).await?;
    assert_eq!(processed, 1);
    assert_eq!(
        mock.state.delete_count.load(Ordering::SeqCst),
        0,
        "an unproven baseline must never send DELETE"
    );
    assert_eq!(
        unresolved_conflict_reasons(&pool, provider).await?,
        vec!["baseline_unknown".to_string()]
    );
    let recorded: (Uuid, String, String, Uuid) = sqlx::query_as(
        "SELECT origin_provider_id,origin_external_id,origin_target_entity,local_id
         FROM sync_live_conflict WHERE domain_id=$1 AND resolved_at IS NULL",
    )
    .bind(provider)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        recorded,
        (
            provider,
            "703".into(),
            InventoryEntity::Site.target_key(),
            site
        )
    );
    assert_eq!(
        live_lifecycle(&pool, provider, site).await?,
        "delete_pending"
    );
    assert_eq!(delete_event_status(&pool, provider).await?, "dead_letter");
    // A replayed attempt is re-queued, then refused by the same unresolved hold
    // before any remote read or DELETE.
    assert_eq!(
        state
            .services
            .outbound_service
            .replay_dead_letter(provider, Some(10))
            .await?,
        1
    );
    assert_eq!(state.services.outbound_service.process_batch(10).await?, 1);
    assert_eq!(
        mock.state.delete_count.load(Ordering::SeqCst),
        0,
        "the replayed attempt must not reach NetBox"
    );
    assert_eq!(
        unresolved_conflict_reasons(&pool, provider).await?,
        vec!["baseline_unknown".to_string()],
        "the durable hold survives the replay instead of becoming work"
    );
    assert_eq!(delete_event_status(&pool, provider).await?, "dead_letter");
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn outbound_delete_holds_when_the_mapping_no_longer_matches() -> TestResult {
    let harness = isolated_app::harness("pip465_hold_mapping", 22).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let app = harness.app.clone();
    let cookie = harness.cookie.clone();
    let suffix = unique_suffix();
    let secret = format!("safe-core-map-{suffix}");
    let name = format!("outbound-map-{suffix}");
    let mock = spawn_mock_netbox(site_record(706, &name)).await?;
    let provider = create_provider(&app, &cookie, &mock.base_url, &secret).await?;
    let config = mapping_document(provider);
    seed_mapping(&state, &config).await?;
    let site = inbound_created_site(&app, &pool, provider, 706, &name, &secret).await?;
    // The active mapping no longer matches the persisted baseline fingerprint.
    sqlx::query(
        "UPDATE sync_live_state SET mapping_fingerprint='stale-baseline' \
         WHERE domain_id=$1 AND local_id=$2",
    )
    .bind(provider)
    .bind(site)
    .execute(&pool)
    .await?;

    enqueue_local_delete(&state, provider, site, &config.reference.to_wire()).await?;
    let processed = state.services.outbound_service.process_batch(10).await?;
    assert_eq!(processed, 1);
    assert_eq!(
        mock.state.delete_count.load(Ordering::SeqCst),
        0,
        "a changed mapping must not authorize DELETE"
    );
    assert_eq!(
        unresolved_conflict_reasons(&pool, provider).await?,
        vec!["mapping_changed".to_string()],
        "the re-configured baseline must persist a durable hold"
    );
    assert_eq!(delete_event_status(&pool, provider).await?, "dead_letter");
    isolated_app::shutdown(harness).await?;
    Ok(())
}
