//! Durable conflict decisions of the canonical safe-core port (PIP-465).
//!
//! The read model, the version fence, idempotent command receipts, typed refusals
//! and the outbox hand-off all run through the REST handlers over a real database.
//! Bindings and live state stay durable-domain scoped, while the outbox signal is
//! transport scoped.
//!
//! Requires PostgreSQL and Redis. Run with:
//! `cargo test --test integration_safe_core_conflicts -- --ignored --test-threads=1`

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use piping_backend::app::AppState;
use piping_backend::contexts::sync::application::lock::DomainLease;
use piping_backend::contexts::sync::domain::{
    ConflictMode, EntityMapping, FieldMapping, InventoryEntity, MappingConfigDocument,
    MappingConfiguration, MappingConfigurationStatus, MappingDirection, MappingTarget, Provider,
    ProviderType,
};
use piping_backend::contexts::sync::infrastructure::persistence::{
    MappingConfigurationRepository, live_state,
};
use piping_backend::contexts::sync::infrastructure::{ProviderRepository, SqlxProviderRepository};

use common::{request, unique_suffix};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// One conflict fixture: a durable domain, the transport attached to it and the
/// local Site whose synchronized state the decision applies to.
struct Fixture {
    domain: Uuid,
    transport: Uuid,
    local_id: Uuid,
    conflict: Uuid,
    /// The acknowledged live field the observation and rebaseline use.
    field: String,
    fingerprint: String,
    mapping_version: String,
}

fn site_entity_mappings(logical_id: Uuid) -> (Vec<EntityMapping>, Vec<FieldMapping>) {
    let entity = InventoryEntity::Site;
    let mapping_id = Uuid::now_v7();
    let mappings = vec![EntityMapping {
        id: mapping_id,
        mapping_config_logical_id: logical_id,
        mapping_config_version_id: 1,
        source_entity: entity.source_key().to_string(),
        target_entity: entity.target_key(),
        enabled: true,
        created_at: Utc::now(),
    }];
    let fields = entity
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
    (mappings, fields)
}

/// One durable domain, provisioned and then detached from its first transport.
///
/// The domain and its inventory_source principal outlive the removed transport,
/// so the fixture keeps a durable identity that is already prepared for a later
/// explicit attachment.
async fn seed_domain(pool: &PgPool) -> TestResult<Uuid> {
    let domain = Uuid::now_v7();
    let providers = SqlxProviderRepository::new(pool.clone());
    providers
        .create(Provider {
            id: domain,
            domain_id: domain,
            name: format!("conflict-domain-{}", unique_suffix()),
            provider_type: ProviderType::Netbox,
            config: json!({}),
            is_enabled: false,
        })
        .await?;
    providers.delete(domain).await?;
    Ok(domain)
}

/// A transport attached to its own durable domain. The two identities differ so a
/// test can tell a domain-scoped row from a transport-scoped one.
async fn seed_transport(pool: &PgPool, domain: Uuid) -> TestResult<Uuid> {
    let transport = Uuid::now_v7();
    SqlxProviderRepository::new(pool.clone())
        .create(Provider {
            id: transport,
            domain_id: domain,
            name: format!("conflict-transport-{}", unique_suffix()),
            provider_type: ProviderType::Netbox,
            config: json!({
                "base_url": "http://127.0.0.1:9",
                "page_size": 100,
                "sync_mode": "bidirectional"
            }),
            is_enabled: true,
        })
        .await?;
    Ok(transport)
}

async fn create_local_site(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    create_inventory_object(
        app,
        cookie,
        "sites",
        json!({ "name": name, "status": "active" }),
    )
    .await
}

async fn create_inventory_object(
    app: &Router,
    cookie: &str,
    collection: &str,
    payload: Value,
) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        "POST",
        &format!("/api/v1/inventory/{collection}"),
        Some(&payload.to_string()),
        Some(cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{collection} create: {body:?}");
    let body: Value = serde_json::from_slice(&body)?;
    Ok(Uuid::parse_str(
        body.get("id")
            .and_then(Value::as_str)
            .ok_or("created object id missing")?,
    )?)
}

async fn fixture(
    state: &AppState,
    cookie: &str,
    app: &Router,
    reason: &str,
    observation: &Value,
) -> TestResult<Fixture> {
    let field = first_site_field()?;
    fixture_for_site_field(state, cookie, app, reason, observation, &field).await
}

async fn fixture_for_site_field(
    state: &AppState,
    cookie: &str,
    app: &Router,
    reason: &str,
    observation: &Value,
    field: &str,
) -> TestResult<Fixture> {
    let pool = &state.db_pool;
    let domain = seed_domain(pool).await?;
    let transport = seed_transport(pool, domain).await?;
    let local_id =
        create_local_site(app, cookie, &format!("conflict-site-{}", unique_suffix())).await?;

    let logical_id = Uuid::now_v7();
    let (mappings, fields) = site_entity_mappings(logical_id);
    let configuration = MappingConfiguration {
        absence_policy: Default::default(),
        selection: None,
        logical_id,
        version_id: 1,
        name: format!("conflict-site-{}", unique_suffix()),
        description: None,
        source_provider_id: transport,
        target: MappingTarget::LocalInventory,
        status: MappingConfigurationStatus::Active,
        direction: MappingDirection::Bidirectional,
        conflict_mode: ConflictMode::FieldLevel,
        created_by: None,
        created_at: Utc::now(),
        retired_at: None,
    };
    state
        .repositories
        .sync_mapping_configurations
        .insert_new_version(&configuration, &mappings, &fields)
        .await?;
    let document: MappingConfigDocument = state
        .repositories
        .sync_mapping_configurations
        .get_document(logical_id, 1)
        .await?
        .ok_or("mapping document")?;
    assert_eq!(
        document.source_domain_id, domain,
        "the resolved document must carry the durable domain, not the transport"
    );

    let external_id = (9000 + u32::from(local_id.as_u64_pair().0 as u16 % 100)).to_string();
    let key = live_state::LiveKey {
        identity: live_state::LiveIdentity {
            domain_id: domain,
            entity: InventoryEntity::Site,
            external_id: Some(external_id),
        },
        local_id,
    };
    let fingerprint = live_state::mapping_fingerprint(&key, &document)?;
    let conflict = seed_bound_conflict(pool, &key, &fingerprint, reason, observation, None).await?;
    sqlx::query(
        "INSERT INTO sync_live_field (domain_id,source_entity,local_id,source_field,field_fingerprint,local_present,local_value,remote_present,remote_value) \
         VALUES ($1,'dcim.sites',$2,$3,'f',true,$4,true,$5)",
    )
    .bind(domain)
    .bind(local_id)
    .bind(field)
    .bind(json!("local"))
    .bind(json!("remote"))
    .execute(pool)
    .await?;
    Ok(Fixture {
        domain,
        transport,
        local_id,
        conflict,
        field: field.to_owned(),
        fingerprint,
        mapping_version: document.reference.to_wire(),
    })
}

async fn seed_bound_conflict(
    pool: &PgPool,
    key: &live_state::LiveKey,
    fingerprint: &str,
    reason: &str,
    observation: &Value,
    origin_provider: Option<Uuid>,
) -> TestResult<Uuid> {
    let domain = key.identity.domain_id;
    let entity = key.identity.entity;
    let source_entity = entity.source_key();
    let target_entity = entity.target_key();
    let local_id = key.local_id;
    let external_id = key.identity.external_id.as_deref().ok_or("no binding id")?;
    sqlx::query(
        "INSERT INTO sync_inventory_binding (domain_id,source_entity,external_id,target_entity,local_id) \
         VALUES ($1,$2,$3,$4,$5)",
    )
    .bind(domain)
    .bind(source_entity)
    .bind(external_id)
    .bind(&target_entity)
    .bind(local_id)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO sync_live_state (domain_id,source_entity,local_id,target_entity,external_id,mapping_fingerprint,lifecycle,local_generation,sync_revision) \
         VALUES ($1,$2,$3,$4,$5,$6,'active',2,3)",
    )
    .bind(domain)
    .bind(source_entity)
    .bind(local_id)
    .bind(&target_entity)
    .bind(external_id)
    .bind(fingerprint)
    .execute(pool)
    .await?;
    let conflict = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO sync_live_conflict (
            id,domain_id,source_entity,local_id,observation_revision,mapping_fingerprint,reason,observation,
            origin_provider_id,origin_external_id,origin_target_entity
         ) VALUES ($1,$2,$3,$4,3,$5,$6,$7,$8,$9,$10)",
    )
    .bind(conflict)
    .bind(domain)
    .bind(source_entity)
    .bind(local_id)
    .bind(fingerprint)
    .bind(reason)
    .bind(observation.clone())
    .bind(origin_provider)
    .bind(origin_provider.map(|_| external_id))
    .bind(origin_provider.map(|_| &target_entity))
    .execute(pool)
    .await?;
    Ok(conflict)
}

/// The mapped field under decision plus one secret-looking field that must never
/// leave the read model unmasked.
fn observation(field: &str) -> Value {
    json!([
        {"field":field,"fingerprint":"f","local_present":true,"local":"kept-local","remote_present":true,"remote":"observed-remote"},
        {"field":"secret_token","fingerprint":"f","local_present":true,"local":"top-secret","remote_present":true,"remote":"top-secret"}
    ])
}

/// The first catalogue field of Site, which the fixture acknowledges.
fn first_site_field() -> TestResult<String> {
    Ok(InventoryEntity::Site
        .field_iter()
        .next()
        .ok_or("site field")?
        .name()
        .to_string())
}

async fn preview(app: &Router, cookie: &str, transport: Uuid, id: Uuid) -> TestResult<Value> {
    let (status, body) = request(
        app,
        "POST",
        &format!("/api/v1/sync/conflicts/{id}/preview?provider_id={transport}"),
        Some("{}"),
        Some(cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    Ok(serde_json::from_slice(&body)?)
}

async fn decide(
    app: &Router,
    cookie: &str,
    transport: Uuid,
    id: Uuid,
    body: &Value,
) -> TestResult<(StatusCode, Value)> {
    let (status, body) = request(
        app,
        "POST",
        &format!("/api/v1/sync/conflicts/{id}/decisions?provider_id={transport}"),
        Some(&body.to_string()),
        Some(cookie),
    )
    .await?;
    Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
}

fn command(preview: &Value, fingerprint: &str, decision: &str, command_id: Uuid) -> Value {
    json!({
        "command_id": command_id,
        "decision": decision,
        "expected_revision": 3,
        "expected_fingerprint": fingerprint,
        "preview_token": preview["preview_token"],
    })
}

async fn unresolved(pool: &PgPool, conflict: Uuid) -> TestResult<bool> {
    let resolved: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT resolved_at FROM sync_live_conflict WHERE id=$1")
            .bind(conflict)
            .fetch_one(pool)
            .await?;
    Ok(resolved.is_none())
}

async fn stored_local_present(
    pool: &PgPool,
    domain: Uuid,
    local_id: Uuid,
    field: &str,
) -> TestResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT local_present FROM sync_live_field \
         WHERE domain_id=$1 AND local_id=$2 AND source_field=$3",
    )
    .bind(domain)
    .bind(local_id)
    .bind(field)
    .fetch_one(pool)
    .await?)
}

async fn decided_audit_count(pool: &PgPool, conflict: Uuid) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM audit_event WHERE target_id=$1 AND event_type='sync.conflict.decided'",
    )
    .bind(conflict)
    .fetch_one(pool)
    .await?)
}

async fn outbound_events(pool: &PgPool, transport: Uuid) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM sync_outbound_event WHERE source_id=$1")
            .bind(transport)
            .fetch_one(pool)
            .await?,
    )
}

fn refused_code<'a>(value: &'a Value, decision: &str) -> Option<&'a str> {
    value
        .as_array()?
        .iter()
        .find(|entry| entry["decision"] == decision)?
        .get("code")?
        .as_str()
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn conflict_read_model_exposes_the_durable_domain() -> TestResult {
    let harness = isolated_app::harness("pip465_conflict_read", 28).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let cookie = harness.cookie.clone();
    let field = first_site_field()?;
    let fixture = fixture(
        &state,
        &cookie,
        &harness.app,
        "manual_conflict",
        &observation(&field),
    )
    .await?;

    let (status, body) = request(
        &harness.app,
        "GET",
        &format!("/api/v1/sync/conflicts?provider_id={}", fixture.transport),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let listed: Value = serde_json::from_slice(&body)?;
    let summary = listed
        .as_array()
        .and_then(|entries| entries.first())
        .ok_or("listed conflict")?;
    assert_eq!(summary["id"], fixture.conflict.to_string());
    assert_eq!(
        summary["domain_id"],
        fixture.domain.to_string(),
        "the read model is domain scoped, not transport scoped"
    );
    assert_eq!(summary["reason"], "manual_conflict");

    let (status, body) = request(
        &harness.app,
        "GET",
        &format!(
            "/api/v1/sync/conflicts/{}?provider_id={}",
            fixture.conflict, fixture.transport
        ),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let detail: Value = serde_json::from_slice(&body)?;
    assert_eq!(detail["conflict"]["domain_id"], fixture.domain.to_string());
    assert_eq!(
        detail["binding"]["domain_id"],
        fixture.domain.to_string(),
        "the binding is reported under its durable domain"
    );
    let fields = detail["observation"].as_array().ok_or("observation")?;
    let secret = fields
        .iter()
        .find(|entry| entry["field"] == "secret_token")
        .ok_or("secret field")?;
    assert_eq!(secret["local"], Value::Null);
    assert_eq!(secret["remote"], Value::Null);
    assert_eq!(secret["masked"], true);
    let allowed: Vec<&str> = detail["allowed_decisions"]
        .as_array()
        .ok_or("allowed")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for decision in ["rebaseline", "keep_local", "unlink"] {
        assert!(allowed.contains(&decision), "{decision}: {allowed:?}");
    }
    assert!(!allowed.contains(&"confirm_delete"));
    assert_eq!(
        refused_code(&detail["refused_decisions"], "keep_remote"),
        Some("CANONICAL_LOCAL_APPLY_NOT_IN_SCOPE"),
        "applying remote values to the native row is not this command"
    );

    let prepared = preview(&harness.app, &cookie, fixture.transport, fixture.conflict).await?;
    assert_eq!(prepared["reason"], "manual_conflict");
    assert_eq!(prepared["observation_revision"], 3);
    assert!(
        prepared["preview_token"]
            .as_str()
            .is_some_and(|token| token.len() == 64),
        "{prepared}"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn keep_remote_and_confirm_delete_are_typed_refusals_without_effect() -> TestResult {
    let harness = isolated_app::harness("pip465_conflict_refuse", 29).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let cookie = harness.cookie.clone();
    let field = first_site_field()?;

    let keep_remote = fixture(
        &state,
        &cookie,
        &harness.app,
        "manual_conflict",
        &observation(&field),
    )
    .await?;
    let prepared = preview(
        &harness.app,
        &cookie,
        keep_remote.transport,
        keep_remote.conflict,
    )
    .await?;
    let (status, receipt) = decide(
        &harness.app,
        &cookie,
        keep_remote.transport,
        keep_remote.conflict,
        &command(
            &prepared,
            &keep_remote.fingerprint,
            "keep_remote",
            Uuid::now_v7(),
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["outcome"], "refused");
    assert_eq!(
        receipt["code"], "CANONICAL_LOCAL_APPLY_NOT_IN_SCOPE",
        "a refused decision names its code instead of performing an effect"
    );
    assert_eq!(receipt["resolved"], false);
    assert!(
        unresolved(&pool, keep_remote.conflict).await?,
        "a refusal keeps the durable hold"
    );
    assert_eq!(outbound_events(&pool, keep_remote.transport).await?, 0);

    let confirm_delete = fixture(
        &state,
        &cookie,
        &harness.app,
        "delete_versus_update",
        &observation(&field),
    )
    .await?;
    let prepared = preview(
        &harness.app,
        &cookie,
        confirm_delete.transport,
        confirm_delete.conflict,
    )
    .await?;
    let (status, receipt) = decide(
        &harness.app,
        &cookie,
        confirm_delete.transport,
        confirm_delete.conflict,
        &command(
            &prepared,
            &confirm_delete.fingerprint,
            "confirm_delete",
            Uuid::now_v7(),
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["outcome"], "refused");
    assert_eq!(receipt["code"], "CONDITIONAL_DELETE_UNAVAILABLE");
    assert_eq!(receipt["resolved"], false);
    assert!(unresolved(&pool, confirm_delete.conflict).await?);
    assert_eq!(
        outbound_events(&pool, confirm_delete.transport).await?,
        0,
        "a refused decision must not create work"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn same_command_repeats_the_stored_receipt_and_a_new_one_is_refused() -> TestResult {
    let harness = isolated_app::harness("pip465_conflict_idempotent", 30).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let cookie = harness.cookie.clone();
    let field = first_site_field()?;
    let fixture = fixture(
        &state,
        &cookie,
        &harness.app,
        "manual_conflict",
        &observation(&field),
    )
    .await?;
    let prepared = preview(&harness.app, &cookie, fixture.transport, fixture.conflict).await?;
    let command_id = Uuid::now_v7();
    let rebaseline = command(&prepared, &fixture.fingerprint, "rebaseline", command_id);

    let (status, receipt) = decide(
        &harness.app,
        &cookie,
        fixture.transport,
        fixture.conflict,
        &rebaseline,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["outcome"], "applied");
    assert_eq!(receipt["resolved"], true);
    assert_eq!(receipt["command_id"], command_id.to_string());
    assert!(!unresolved(&pool, fixture.conflict).await?);
    assert_eq!(
        decided_audit_count(&pool, fixture.conflict).await?,
        1,
        "the applied command is audited once"
    );

    let (status, replay) = decide(
        &harness.app,
        &cookie,
        fixture.transport,
        fixture.conflict,
        &rebaseline,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["command_id"], receipt["command_id"]);
    assert_eq!(replay["preview_token"], receipt["preview_token"]);
    assert_eq!(replay["outcome"], "applied");
    assert_eq!(
        decided_audit_count(&pool, fixture.conflict).await?,
        1,
        "a repeated command must not record a second effect"
    );

    let other = command(
        &prepared,
        &fixture.fingerprint,
        "keep_local",
        Uuid::now_v7(),
    );
    let (status, body) = decide(
        &harness.app,
        &cookie,
        fixture.transport,
        fixture.conflict,
        &other,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a different command id on a decided conflict is a typed conflict: {body}"
    );
    assert!(
        body.to_string().contains("already_decided"),
        "the refusal names the decided conflict instead of applying the command: {body}"
    );
    let stored: Uuid =
        sqlx::query_scalar("SELECT decision_command_id FROM sync_live_conflict WHERE id=$1")
            .bind(fixture.conflict)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored, command_id, "the first receipt stays authoritative");
    assert_eq!(
        outbound_events(&pool, fixture.transport).await?,
        0,
        "the refused command creates no work"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn keep_local_enqueues_one_update_through_the_resolved_transport() -> TestResult {
    let harness = isolated_app::harness("pip465_conflict_keep", 31).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let cookie = harness.cookie.clone();
    let field = first_site_field()?;
    let fixture = fixture(
        &state,
        &cookie,
        &harness.app,
        "timestamp_ambiguous",
        &observation(&field),
    )
    .await?;
    let prepared = preview(&harness.app, &cookie, fixture.transport, fixture.conflict).await?;
    let keep_local = command(
        &prepared,
        &fixture.fingerprint,
        "keep_local",
        Uuid::now_v7(),
    );
    let (status, receipt) = decide(
        &harness.app,
        &cookie,
        fixture.transport,
        fixture.conflict,
        &keep_local,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["outcome"], "queued");
    assert!(
        receipt["outbound_event_id"].as_str().is_some(),
        "keep_local reports the queued outbox row: {receipt}"
    );

    let (source_id, operation, payload): (Uuid, String, Value) = sqlx::query_as(
        "SELECT source_id,operation,payload FROM sync_outbound_event WHERE source_id=$1",
    )
    .bind(fixture.transport)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        source_id, fixture.transport,
        "the outbox is transport scoped"
    );
    assert_eq!(operation, "update");
    assert_eq!(payload["local_id"], fixture.local_id.to_string());
    assert_eq!(
        payload["mapping_version"], fixture.mapping_version,
        "the queued work pins the active mapping version"
    );
    let bindings: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sync_inventory_binding WHERE domain_id=$1")
            .bind(fixture.domain)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        bindings, 1,
        "the binding stays under the durable domain after the transport-scoped signal"
    );
    let live_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_live_state WHERE domain_id=$1 AND local_id=$2",
    )
    .bind(fixture.domain)
    .bind(fixture.local_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(live_rows, 1);

    let (status, replay) = decide(
        &harness.app,
        &cookie,
        fixture.transport,
        fixture.conflict,
        &keep_local,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["outcome"], "queued");
    assert_eq!(replay["outbound_event_id"], receipt["outbound_event_id"]);
    assert_eq!(
        outbound_events(&pool, fixture.transport).await?,
        1,
        "a repeated command must not enqueue a second update"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn rebaseline_clears_the_unresolved_conflict() -> TestResult {
    let harness = isolated_app::harness("pip465_conflict_rebaseline", 32).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let cookie = harness.cookie.clone();
    let field = first_site_field()?;
    let fixture = fixture(
        &state,
        &cookie,
        &harness.app,
        "manual_conflict",
        &observation(&field),
    )
    .await?;
    let prepared = preview(&harness.app, &cookie, fixture.transport, fixture.conflict).await?;
    let (status, receipt) = decide(
        &harness.app,
        &cookie,
        fixture.transport,
        fixture.conflict,
        &command(
            &prepared,
            &fixture.fingerprint,
            "rebaseline",
            Uuid::now_v7(),
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["outcome"], "applied");
    assert_eq!(receipt["resolved"], true);
    assert!(
        !unresolved(&pool, fixture.conflict).await?,
        "rebaseline clears the unresolved conflict"
    );

    let (local, remote): (Value, Value) = sqlx::query_as(
        "SELECT local_value,remote_value FROM sync_live_field \
         WHERE domain_id=$1 AND local_id=$2 AND source_field=$3",
    )
    .bind(fixture.domain)
    .bind(fixture.local_id)
    .bind(&fixture.field)
    .fetch_one(&pool)
    .await?;
    let observation = observation(&fixture.field);
    assert_eq!(local, observation[0]["local"]);
    assert_eq!(remote, observation[0]["remote"]);

    let (revision, generation, acknowledged): (i64, i64, i64) = sqlx::query_as(
        "SELECT sync_revision,local_generation,acknowledged_generation FROM sync_live_state \
         WHERE domain_id=$1 AND local_id=$2",
    )
    .bind(fixture.domain)
    .bind(fixture.local_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(revision, 4, "the decision advances the revision fence");
    assert_eq!(acknowledged, generation);

    let (status, body) = request(
        &harness.app,
        "GET",
        &format!(
            "/api/v1/sync/conflicts?provider_id={}&resolved=false",
            fixture.transport
        ),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let open: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        open.as_array().map(Vec::len),
        Some(0),
        "the decided conflict leaves the unresolved list"
    );
    let (status, body) = request(
        &harness.app,
        "GET",
        &format!(
            "/api/v1/sync/conflicts?provider_id={}&resolved=true",
            fixture.transport
        ),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let resolved: Value = serde_json::from_slice(&body)?;
    assert_eq!(resolved.as_array().map(Vec::len), Some(1));
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn a_competing_domain_lease_refuses_the_decision_and_stores_no_receipt() -> TestResult {
    let harness = isolated_app::harness("pip465_conflict_lease", 33).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let cookie = harness.cookie.clone();
    let field = first_site_field()?;

    let blocked = fixture(
        &state,
        &cookie,
        &harness.app,
        "manual_conflict",
        &observation(&field),
    )
    .await?;
    let prepared = preview(&harness.app, &cookie, blocked.transport, blocked.conflict).await?;
    let command_id = Uuid::now_v7();
    let rebaseline = command(&prepared, &blocked.fingerprint, "rebaseline", command_id);

    // Another writer already owns the conflict's durable domain.
    let competing = DomainLease::acquire(state.redis.clone(), blocked.domain, 60).await?;
    let (status, body) = decide(
        &harness.app,
        &cookie,
        blocked.transport,
        blocked.conflict,
        &rebaseline,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "the competing lease refuses the decision: {body}"
    );
    assert!(
        unresolved(&pool, blocked.conflict).await?,
        "a refused writer leaves the conflict unresolved"
    );
    let stored: Option<Uuid> =
        sqlx::query_scalar("SELECT decision_command_id FROM sync_live_conflict WHERE id=$1")
            .bind(blocked.conflict)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored, None, "a refused writer stores no receipt");
    assert_eq!(
        decided_audit_count(&pool, blocked.conflict).await?,
        0,
        "a refused writer records no decision"
    );

    // The lease that decides is the durable domain, not the transport: holding
    // the transport id does not block the decision on that domain.
    let applied = fixture(
        &state,
        &cookie,
        &harness.app,
        "manual_conflict",
        &observation(&field),
    )
    .await?;
    let prepared = preview(&harness.app, &cookie, applied.transport, applied.conflict).await?;
    let transport_lease = DomainLease::acquire(state.redis.clone(), applied.transport, 60).await?;
    let (status, receipt) = decide(
        &harness.app,
        &cookie,
        applied.transport,
        applied.conflict,
        &command(
            &prepared,
            &applied.fingerprint,
            "rebaseline",
            Uuid::now_v7(),
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["outcome"], "applied");
    assert!(
        !unresolved(&pool, applied.conflict).await?,
        "a transport-scoped lease is not the writer lease of the domain"
    );

    drop(competing);
    drop(transport_lease);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn a_conflict_is_scoped_to_its_source_transport() -> TestResult {
    let harness = isolated_app::harness("pip476_conflict_scope", 34).await?;
    let state = harness.state.clone();
    let cookie = harness.cookie.clone();
    let field = first_site_field()?;
    let first = fixture(
        &state,
        &cookie,
        &harness.app,
        "manual_conflict",
        &observation(&field),
    )
    .await?;
    let second = fixture(
        &state,
        &cookie,
        &harness.app,
        "manual_conflict",
        &observation(&field),
    )
    .await?;

    let (status, body) = request(
        &harness.app,
        "GET",
        &format!(
            "/api/v1/sync/conflicts/{}?provider_id={}",
            first.conflict, second.transport
        ),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another source's conflict is not disclosed: {body:?}"
    );

    let (status, body) = request(
        &harness.app,
        "GET",
        &format!(
            "/api/v1/sync/conflicts/{}?provider_id={}",
            first.conflict, first.transport
        ),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body:?}");

    let (status, body) = request(
        &harness.app,
        "GET",
        &format!("/api/v1/sync/conflicts?provider_id={}", second.transport),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let listed: Value = serde_json::from_slice(&body)?;
    assert!(
        !listed
            .as_array()
            .ok_or("list")?
            .iter()
            .any(|row| row["id"] == first.conflict.to_string()),
        "the list is bound to one transport: {listed}"
    );

    let (status, body) = request(
        &harness.app,
        "POST",
        &format!(
            "/api/v1/sync/conflicts/{}/preview?provider_id={}",
            first.conflict, second.transport
        ),
        Some("{}"),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body:?}");

    let (status, body) = request(
        &harness.app,
        "GET",
        "/api/v1/sync/conflicts",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the source transport is mandatory, never inferred: {body:?}"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn rebaseline_requires_proven_presence_and_applies_a_real_false() -> TestResult {
    let harness = isolated_app::harness("pip476_conflict_evidence", 35).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let cookie = harness.cookie.clone();
    let field = first_site_field()?;

    let incomplete = json!([
        {"field": field.clone(), "fingerprint": "f", "local": "local-but-unproven", "remote_present": true, "remote": "remote"}
    ]);
    let broken = fixture(
        &state,
        &cookie,
        &harness.app,
        "manual_conflict",
        &incomplete,
    )
    .await?;
    let prepared = preview(&harness.app, &cookie, broken.transport, broken.conflict).await?;
    let allowed: Vec<&str> = prepared["allowed_decisions"]
        .as_array()
        .ok_or("allowed")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        !allowed.contains(&"rebaseline"),
        "unproven presence must not be offered: {prepared}"
    );
    assert_eq!(
        refused_code(&prepared["refused_decisions"], "rebaseline"),
        Some("OBSERVATION_EVIDENCE_UNAVAILABLE")
    );

    let (status, receipt) = decide(
        &harness.app,
        &cookie,
        broken.transport,
        broken.conflict,
        &command(&prepared, &broken.fingerprint, "rebaseline", Uuid::now_v7()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["outcome"], "refused");
    assert_eq!(receipt["code"], "OBSERVATION_EVIDENCE_UNAVAILABLE");
    assert_eq!(receipt["resolved"], false);
    assert!(unresolved(&pool, broken.conflict).await?);
    assert!(
        stored_local_present(&pool, broken.domain, broken.local_id, &field).await?,
        "a refused rebaseline must not write an absent value"
    );

    // A nullable Site column can carry either absence or an explicit null.
    let field = "time_zone";
    let valid_presence = json!([
        {"field":field,"fingerprint":"f","local_present":false,"local":null,"remote_present":true,"remote":null}
    ]);
    let control = fixture_for_site_field(
        &state,
        &cookie,
        &harness.app,
        "manual_conflict",
        &valid_presence,
        field,
    )
    .await?;
    let prepared = preview(&harness.app, &cookie, control.transport, control.conflict).await?;
    let allowed: Vec<&str> = prepared["allowed_decisions"]
        .as_array()
        .ok_or("allowed")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        allowed.contains(&"rebaseline"),
        "both explicit presence flags are proven evidence: {prepared}"
    );

    let (status, receipt) = decide(
        &harness.app,
        &cookie,
        control.transport,
        control.conflict,
        &command(
            &prepared,
            &control.fingerprint,
            "rebaseline",
            Uuid::now_v7(),
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["outcome"], "applied");
    assert_eq!(receipt["resolved"], true);
    let (local_present, local_sql_null, remote_present, remote_sql_null, remote_json_type): (
        bool,
        bool,
        bool,
        bool,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT local_present, local_value IS NULL, remote_present, remote_value IS NULL, \
                 jsonb_typeof(remote_value) \
         FROM sync_live_field \
         WHERE domain_id=$1 AND source_entity='dcim.sites' AND local_id=$2 AND source_field=$3",
    )
    .bind(control.domain)
    .bind(control.local_id)
    .bind(field)
    .fetch_one(&pool)
    .await?;
    assert!(!local_present);
    assert!(local_sql_null, "absence must write SQL NULL");
    assert!(remote_present);
    assert!(!remote_sql_null, "explicit null must not write SQL NULL");
    assert_eq!(remote_json_type.as_deref(), Some("null"));

    let (status, body) = request(
        &harness.app,
        "GET",
        &format!(
            "/api/v1/sync/conflicts/{}?provider_id={}",
            control.conflict, control.transport
        ),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let detail: Value = serde_json::from_slice(&body)?;
    assert_eq!(detail["conflict"]["resolved"], true);
    let baseline = detail["baseline"].as_array().ok_or("baseline")?;
    let entry = baseline
        .iter()
        .find(|entry| entry["field"].as_str() == Some(field))
        .ok_or("baseline field")?;
    assert_eq!(entry["local_present"], false);
    assert_eq!(entry.get("local"), Some(&Value::Null));
    assert_eq!(entry["remote_present"], true);
    assert_eq!(entry.get("remote"), Some(&Value::Null));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

async fn login_scoped_conflict_reader(
    harness: &isolated_app::Harness,
    source: Uuid,
    objects: &[Uuid],
    additional_policies: &[Value],
) -> TestResult<String> {
    let user = Uuid::now_v7();
    let username = format!("conflict-read-{user}");
    let pool = &harness.state.db_pool;
    sqlx::query(
        "INSERT INTO identity_user (id,username,email,status,auth_source) \
         VALUES ($1,$2,$3,'active','local')",
    )
    .bind(user)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) \
         SELECT $1,c.password_hash,now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2",
    )
    .bind(user)
    .bind(common::TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;

    let mut resources = vec![format!("inventory:source:{source}")];
    resources.extend(objects.iter().map(|id| format!("inventory:{id}")));
    let scoped_read = json!({"name":"conflict reader scope", "effect":"allow",
                            "resource_types":["inventory"], "resources":resources});
    for mut policy in std::iter::once(scoped_read).chain(additional_policies.iter().cloned()) {
        policy["actions"] = json!(["READ"]);
        policy["subjects"] = json!([format!("user:{user}")]);
        policy["enabled"] = json!(true);
        let (status, body) = request(
            &harness.app,
            "POST",
            "/api/v1/admin/access-control/policies",
            Some(&policy.to_string()),
            Some(&harness.cookie),
        )
        .await?;
        assert!(status.is_success(), "policy creation: {status} {body:?}");
    }

    common::login_and_get_cookie(&harness.app, &username, common::TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "scoped reader login failed".into())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn scoped_reader_pages_only_bound_conflicts_for_visible_hosts() -> TestResult {
    let harness = isolated_app::harness("pip476_conflict_reader", 36).await?;
    let app = &harness.app;
    let admin = &harness.cookie;
    let pool = &harness.state.db_pool;
    let domain = seed_domain(pool).await?;
    let transport = seed_transport(pool, domain).await?;
    let other_domain = seed_domain(pool).await?;
    let other_transport = seed_transport(pool, other_domain).await?;

    let region = create_inventory_object(
        app,
        admin,
        "regions",
        json!({"name":"Visible region", "slug":"visible-region"}),
    )
    .await?;
    let denied_region = create_inventory_object(
        app,
        admin,
        "regions",
        json!({"name":"Denied region", "slug":"denied-region"}),
    )
    .await?;
    let (device, _) = common::seed_device(pool, "conflict-host").await?;
    let site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(device)
        .fetch_one(pool)
        .await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE dcim_site SET region_id=$2 WHERE id=$1")
        .bind(site)
        .bind(region)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let denied_site = create_inventory_object(
        app,
        admin,
        "sites",
        json!({"name":"Denied host site", "status":"active", "region_id":denied_region}),
    )
    .await?;
    let vm = create_inventory_object(
        app,
        admin,
        "virtual_machines",
        json!({"name":"Visible VM", "site_id":site, "status":"active"}),
    )
    .await?;
    let denied_vm = create_inventory_object(
        app,
        admin,
        "virtual_machines",
        json!({"name":"Region denied VM", "site_id":denied_site, "status":"active"}),
    )
    .await?;
    let other_site = create_local_site(app, admin, "Other source site").await?;
    let unbound_site = create_local_site(app, admin, "Previously bound site").await?;

    let seed = |domain_id, entity, local_id: Uuid| async move {
        let key = live_state::LiveKey {
            identity: live_state::LiveIdentity {
                domain_id,
                entity,
                external_id: Some(local_id.to_string()),
            },
            local_id,
        };
        seed_bound_conflict(
            pool,
            &key,
            "read-fixture",
            "manual_conflict",
            &observation("name"),
            None,
        )
        .await
    };
    let device_conflict = seed(domain, InventoryEntity::Device, device).await?;
    let vm_conflict = seed(domain, InventoryEntity::VirtualMachine, vm).await?;
    let region_denied = seed(domain, InventoryEntity::VirtualMachine, denied_vm).await?;
    let object_denied = seed(domain, InventoryEntity::Site, denied_site).await?;
    let other_conflict = seed(other_domain, InventoryEntity::Site, other_site).await?;
    let unbound = seed(domain, InventoryEntity::Site, unbound_site).await?;
    sqlx::query("DELETE FROM sync_inventory_binding WHERE domain_id=$1 AND local_id=$2")
        .bind(domain)
        .bind(unbound_site)
        .execute(pool)
        .await?;
    // A hidden row must not consume the first slot, even when it sorts first.
    sqlx::query(
        "UPDATE sync_live_conflict SET created_at=(SELECT max(created_at) FROM sync_live_conflict) + interval '1 second' \
         WHERE id=$1",
    )
    .bind(object_denied)
    .execute(pool)
    .await?;

    let reader = login_scoped_conflict_reader(
        &harness,
        transport,
        &[device, vm, denied_vm, denied_site, other_site, unbound_site],
        &[
            json!({"name":"conflict object deny", "effect":"deny",
                   "resource_types":["inventory"], "resources":[format!("inventory:{denied_site}")]}),
            json!({"name":"conflict host read", "effect":"allow",
                   "resource_types":["connection_target"], "resources":["*"]}),
            json!({"name":"conflict host region deny", "effect":"deny",
                   "resource_types":["connection_target"], "resources":["*"],
                   "constraints":{"attributes":{"region_id":denied_region.to_string()}}}),
        ],
    )
    .await?;
    let list = format!("/api/v1/sync/conflicts?provider_id={transport}&limit=1");
    let mut visible = Vec::new();
    for (offset, expected_size) in [1, 1, 0].into_iter().enumerate() {
        let (status, body) = request(
            app,
            "GET",
            &format!("{list}&offset={offset}"),
            None,
            Some(&reader),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let entries: Vec<Value> = serde_json::from_slice(&body)?;
        assert_eq!(entries.len(), expected_size);
        for entry in entries {
            visible.push(Uuid::parse_str(entry["id"].as_str().ok_or("conflict id")?)?);
        }
    }
    visible.sort_unstable();
    let mut expected = [device_conflict, vm_conflict];
    expected.sort_unstable();
    assert_eq!(visible.as_slice(), &expected);

    for (conflict, object) in [(device_conflict, device), (vm_conflict, vm)] {
        let (status, body) = request(
            app,
            "GET",
            &format!("/api/v1/sync/conflicts/{conflict}?provider_id={transport}"),
            None,
            Some(&reader),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let detail: Value = serde_json::from_slice(&body)?;
        assert_eq!(detail["conflict"]["local_id"], object.to_string());
    }
    let prepared = preview(app, &reader, transport, vm_conflict).await?;
    assert_eq!(prepared["allowed_decisions"], json!([]));

    for conflict in [object_denied, region_denied, unbound, other_conflict] {
        for (method, suffix) in [("GET", ""), ("POST", "/preview")] {
            let (status, body) = request(
                app,
                method,
                &format!("/api/v1/sync/conflicts/{conflict}{suffix}?provider_id={transport}"),
                None,
                Some(&reader),
            )
            .await?;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body:?}");
        }
    }
    let (status, body) = request(
        app,
        "GET",
        &format!("/api/v1/sync/conflicts?provider_id={other_transport}"),
        None,
        Some(&reader),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body:?}");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

async fn assert_inventory_policy_decision(
    app: &Router,
    admin: &str,
    user_id: &str,
    action: &str,
    resource_id: Option<&str>,
    expected: &str,
) -> TestResult {
    let evaluation = json!({
        "user_id": user_id, "action": action, "resource_type": "inventory", "resource_id": resource_id,
    });
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/admin/access-control/access-evaluations",
        Some(&evaluation.to_string()),
        Some(admin),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let result: Value = serde_json::from_slice(&body)?;
    assert_eq!(result["decision"], expected, "{action} on {resource_id:?}");
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn an_applied_unlink_replays_without_reopening_conflict_evidence() -> TestResult {
    let harness = isolated_app::harness("pip476_unlink_replay", 37).await?;
    let app = &harness.app;
    let admin = &harness.cookie;
    let pool = &harness.state.db_pool;
    let field = first_site_field()?;
    let fixture = fixture(
        &harness.state,
        admin,
        app,
        "manual_conflict",
        &observation(&field),
    )
    .await?;
    let prepared = preview(app, admin, fixture.transport, fixture.conflict).await?;
    let unlink = command(&prepared, &fixture.fingerprint, "unlink", Uuid::now_v7());
    let (status, applied) =
        decide(app, admin, fixture.transport, fixture.conflict, &unlink).await?;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["outcome"], "applied");
    assert_eq!(applied["resolved"], true);

    let (status, replayed) =
        decide(app, admin, fixture.transport, fixture.conflict, &unlink).await?;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(replayed, applied);
    let reader =
        login_scoped_conflict_reader(&harness, fixture.transport, &[fixture.local_id], &[]).await?;
    let (status, body) = request(app, "GET", "/api/v1/auth/me", None, Some(&reader)).await?;
    assert_eq!(status, StatusCode::OK);
    let reader_session: Value = serde_json::from_slice(&body)?;
    let reader_id = reader_session["user_id"].as_str().ok_or("reader user id")?;
    assert_inventory_policy_decision(app, admin, reader_id, "EXECUTE", None, "deny").await?;
    let (status, _) = decide(app, &reader, fixture.transport, fixture.conflict, &unlink).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    assert_eq!(applied["conflict_id"], fixture.conflict.to_string());
    assert_eq!(applied["command_id"], unlink["command_id"]);
    assert_eq!(applied["decision"], "unlink");
    let command_id = applied["command_id"].as_str().ok_or("Unlink command id")?;
    let (actor_kind, actor_user_id, actor_sp_id): (String, Option<Uuid>, Option<Uuid>) =
        sqlx::query_as(
            "SELECT actor_kind, actor_user_id, actor_service_principal_id \
             FROM audit_event \
             WHERE target_type='sync_live_conflict' AND target_id=$1 \
               AND event_type='sync.conflict.decided' AND metadata->>'command_id'=$2",
        )
        .bind(fixture.conflict)
        .bind(command_id)
        .fetch_one(pool)
        .await?;
    assert_eq!(actor_kind, "user");
    assert!(actor_sp_id.is_none());
    let actor_id = actor_user_id
        .filter(|id| !id.is_nil())
        .ok_or("applied Unlink audit has no user identity")?
        .to_string();
    let (status, body) = request(app, "GET", "/api/v1/auth/me", None, Some(admin)).await?;
    assert_eq!(status, StatusCode::OK);
    let actor_session: Value = serde_json::from_slice(&body)?;
    assert_eq!(actor_session["user_id"], actor_id);
    let resource = format!("inventory:{}", fixture.local_id);
    let policies = "/api/v1/admin/access-control/policies";
    for (denied_action, other_action) in [("UPDATE", "DELETE"), ("DELETE", "UPDATE")] {
        let deny = json!({
            "name": format!("unlink replay denies {denied_action}"),
            "effect": "deny", "actions": [denied_action], "resource_types": ["inventory"],
            "subjects": [format!("user:{actor_id}")], "resources": [resource], "enabled": true,
        });
        let (status, body) =
            request(app, "POST", policies, Some(&deny.to_string()), Some(admin)).await?;
        assert_eq!(status, StatusCode::OK);
        let policy: Value = serde_json::from_slice(&body)?;
        let policy_id = policy["id"].as_str().ok_or("deny policy id")?;

        assert_inventory_policy_decision(app, admin, &actor_id, "EXECUTE", None, "allow").await?;
        for (action, expected) in [(denied_action, "deny"), (other_action, "allow")] {
            assert_inventory_policy_decision(
                app,
                admin,
                &actor_id,
                action,
                Some(&resource),
                expected,
            )
            .await?;
        }
        let (status, denied) =
            decide(app, admin, fixture.transport, fixture.conflict, &unlink).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{denied_action} denied");
        assert_eq!(denied["code"], "403");
        for key in ["command_id", "outcome", "details"] {
            assert!(denied.get(key).is_none(), "denied replay disclosed {key}");
        }
        let (stored, audit_count): (Value, i64) = sqlx::query_as(
            "SELECT decision_result, (SELECT count(*) FROM audit_event WHERE target_id=$1) \
             FROM sync_live_conflict WHERE id=$1 AND resolved_at IS NOT NULL",
        )
        .bind(fixture.conflict)
        .fetch_one(pool)
        .await?;
        assert_eq!(stored, applied);
        assert_eq!(audit_count, 1, "denied replay must not add conflict audit");
        assert_eq!(outbound_events(pool, fixture.transport).await?, 0);

        let (status, _) = request(
            app,
            "DELETE",
            &format!("{policies}/{policy_id}"),
            None,
            Some(admin),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let (status, replayed) =
            decide(app, admin, fixture.transport, fixture.conflict, &unlink).await?;
        assert_eq!(status, StatusCode::OK, "{denied_action} restored");
        assert_eq!(replayed, applied);
    }

    let mut changed = unlink;
    changed["expected_revision"] = json!(4);
    let (status, _) = decide(app, admin, fixture.transport, fixture.conflict, &changed).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        decided_audit_count(pool, fixture.conflict).await?,
        1,
        "replay does not perform a second mutation"
    );

    for (method, suffix) in [("GET", ""), ("POST", "/preview")] {
        let (status, body) = request(
            app,
            method,
            &format!(
                "/api/v1/sync/conflicts/{}{suffix}?provider_id={}",
                fixture.conflict, fixture.transport
            ),
            None,
            Some(admin),
        )
        .await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body:?}");
    }
    let (status, body) = request(
        app,
        "GET",
        &format!(
            "/api/v1/sync/conflicts?provider_id={}&resolved=true",
            fixture.transport
        ),
        None,
        Some(admin),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(serde_json::from_slice::<Value>(&body)?, json!([]));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn addressed_source_domain_deny_hides_conflicts_from_scoped_reader() -> TestResult {
    let harness = isolated_app::harness("pip476_source_domain_read", 38).await?;
    let app = &harness.app;
    let admin = &harness.cookie;
    let pool = &harness.state.db_pool;
    let site = create_local_site(app, admin, "Source policy site").await?;
    let mut sources = Vec::new();
    for name in ["Restricted source VM", "Independent source VM"] {
        let domain = seed_domain(pool).await?;
        let transport = seed_transport(pool, domain).await?;
        let vm = create_inventory_object(
            app,
            admin,
            "virtual_machines",
            json!({"name":name, "site_id":site, "status":"active"}),
        )
        .await?;
        let key = live_state::LiveKey {
            identity: live_state::LiveIdentity {
                domain_id: domain,
                entity: InventoryEntity::VirtualMachine,
                external_id: Some(vm.to_string()),
            },
            local_id: vm,
        };
        let conflict = seed_bound_conflict(
            pool,
            &key,
            "source-policy-fixture",
            "manual_conflict",
            &observation("name"),
            None,
        )
        .await?;
        sources.push((domain, transport, vm, conflict));
    }
    let (domain, source, vm, _) = sources[0];
    let (_, other_source, other_vm, _) = sources[1];
    let readable_missing_source = Uuid::now_v7();
    let reader = login_scoped_conflict_reader(
        &harness,
        source,
        &[vm, other_vm],
        &[
            json!({
                "name":"other source and addressed missing source", "effect":"allow",
                "resource_types":["inventory"], "resources":[
                    format!("inventory:source:{other_source}"),
                    format!("inventory:source:{readable_missing_source}"),
                ],
            }),
            json!({"name":"source policy host read", "effect":"allow",
                   "resource_types":["connection_target"], "resources":["*"]}),
        ],
    )
    .await?;

    let (status, body) = request(app, "GET", "/api/v1/auth/me", None, Some(&reader)).await?;
    assert_eq!(status, StatusCode::OK);
    let user: Value = serde_json::from_slice(&body)?;
    let user_id = user["user_id"].as_str().ok_or("reader user id")?;
    for apply_deny in [false, true] {
        if apply_deny {
            let deny = json!({
                "name": "addressed source domain deny", "effect": "deny", "actions": ["READ"],
                "resource_types": ["inventory"], "subjects": [format!("user:{user_id}")],
                "resources": [format!("inventory:source:{source}"), format!("inventory:source:{other_source}")],
                "constraints": { "sync_domain_id": domain }, "enabled": true,
            });
            let (status, _) = request(
                app,
                "POST",
                "/api/v1/admin/access-control/policies",
                Some(&deny.to_string()),
                Some(admin),
            )
            .await?;
            assert!(status.is_success(), "policy creation: {status}");
        }
        for &(_, transport, local_id, conflict) in &sources {
            let list = format!("/api/v1/sync/conflicts?provider_id={transport}");
            let detail = format!("/api/v1/sync/conflicts/{conflict}?provider_id={transport}");
            for (path, is_list) in [(&list, true), (&detail, false)] {
                let (status, body) = request(app, "GET", path, None, Some(&reader)).await?;
                let data: Value = serde_json::from_slice(&body)?;
                if apply_deny && transport == source {
                    assert_eq!(status, StatusCode::FORBIDDEN);
                    assert!(data.is_object());
                    for key in ["baseline", "observation", "conflict", "items", "total"] {
                        assert!(data.get(key).is_none(), "error disclosed {key}");
                    }
                } else {
                    assert_eq!(status, StatusCode::OK);
                    if is_list {
                        assert_eq!(data.as_array().map(Vec::len), Some(1));
                        assert_eq!(data[0]["id"], conflict.to_string());
                    } else {
                        assert_eq!(data["conflict"]["local_id"], local_id.to_string());
                    }
                }
            }
        }
    }

    for (transport, expected) in [
        (Uuid::now_v7(), StatusCode::FORBIDDEN),
        (readable_missing_source, StatusCode::NOT_FOUND),
    ] {
        let (status, _) = request(
            app,
            "GET",
            &format!("/api/v1/sync/conflicts?provider_id={transport}"),
            None,
            Some(&reader),
        )
        .await?;
        assert_eq!(status, expected);
    }

    isolated_app::shutdown(harness).await?;
    Ok(())
}

async fn response_headers(
    app: &Router,
    uri: &str,
    cookie: Option<&str>,
) -> TestResult<(StatusCode, HeaderMap)> {
    let mut builder = Request::builder().uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header("cookie", cookie);
    }
    let response = app.clone().oneshot(builder.body(Body::empty())?).await?;
    let status = response.status();
    Ok((status, response.headers().clone()))
}

fn cache_control(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
}

fn assert_link_unavailable(status: StatusCode, body: &[u8]) -> TestResult {
    assert_eq!(status, StatusCode::NOT_FOUND);
    let envelope: Value = serde_json::from_slice(body)?;
    assert_eq!(envelope["code"], "NOT_FOUND");
    assert_eq!(envelope["message"], "Discrepancy link unavailable");
    assert!(
        envelope
            .as_object()
            .is_some_and(|fields| fields.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "code" | "message" | "reason_code" | "trace_id"
                )
            }))
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn object_link_requires_current_vm_and_reachable_source_without_sync_writes() -> TestResult {
    let harness = isolated_app::harness("pip476_object_link", 42).await?;
    let app = &harness.app;
    let admin = &harness.cookie;
    let pool = &harness.state.db_pool;
    let domain = seed_domain(pool).await?;
    let transport = seed_transport(pool, domain).await?;
    let region = create_inventory_object(
        app,
        admin,
        "regions",
        json!({"name":"Link region","slug":"link-region"}),
    )
    .await?;
    let site = create_inventory_object(
        app,
        admin,
        "sites",
        json!({"name":"Link site","status":"active","region_id":region}),
    )
    .await?;
    let vm = create_inventory_object(
        app,
        admin,
        "virtual_machines",
        json!({"name":"Link VM","site_id":site,"status":"active"}),
    )
    .await?;
    let key_for = |entity, id| live_state::LiveKey {
        identity: live_state::LiveIdentity {
            domain_id: domain,
            entity,
            external_id: Some("943".into()),
        },
        local_id: id,
    };
    let old_conflict = seed_bound_conflict(
        pool,
        &key_for(InventoryEntity::Site, site),
        "legacy",
        "manual_conflict",
        &observation("name"),
        None,
    )
    .await?;
    let conflict = seed_bound_conflict(
        pool,
        &key_for(InventoryEntity::VirtualMachine, vm),
        "vm-fence",
        "manual_conflict",
        &observation("name"),
        Some(transport),
    )
    .await?;
    let hidden = login_scoped_conflict_reader(
        &harness, transport, &[vm], &[
            json!({"name":"collection read", "effect":"allow", "resource_types":["inventory"], "resources":["*"]}),
            json!({"name":"host read", "effect":"allow", "resource_types":["connection_target"], "resources":["*"]}),
            json!({"name":"hidden VM region", "effect":"deny", "resource_types":["connection_target"],
                "resources":["*"], "constraints":{"attributes":{"region_id":region}}}),
        ],
    ).await?;
    let token_body = json!({
        "name": "object link token",
        "scopes": [
            {"action":"read","resource_type":"inventory","resource_pattern":format!("inventory:{vm}")},
            {"action":"read","resource_type":"inventory","resource_pattern":format!("inventory:source:{transport}")},
            {"action":"read","resource_type":"connection_target","resource_pattern":"*"},
        ],
    });
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&token_body.to_string()),
        Some(admin),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let token_payload: Value = serde_json::from_slice(&body)?;
    let bearer = token_payload["token_value"]
        .as_str()
        .ok_or("issued token missing")?;

    let sync_snapshot = || async {
        sqlx::query_as::<_, (String, String, String, i64, i64)>(
            "SELECT c.xmin::text, s.xmin::text, b.xmin::text,
                    (SELECT count(*) FROM sync_outbound_event),
                    (SELECT count(*) FROM audit_event WHERE event_type='sync.conflict.decided')
             FROM sync_live_conflict c JOIN sync_live_state s USING (domain_id, source_entity, local_id)
             JOIN sync_inventory_binding b USING (domain_id, source_entity, local_id)
             WHERE c.id=$1",
        )
        .bind(conflict)
        .fetch_one(pool)
        .await
    };
    let before = sync_snapshot().await?;
    let object_uri = format!("/api/v1/inventory/virtual_machines/{vm}");
    let source_uri = format!("/api/v1/providers/{transport}");
    let conflict_uri = format!("/api/v1/sync/conflicts/{conflict}?provider_id={transport}");
    let link_uri = |object_type, id| {
        format!("/api/v1/sync/conflicts/object-link?object_type={object_type}&object_id={id}")
    };
    let vm_link = link_uri("virtualization.virtualmachine", vm);
    let unauth = response_headers(app, &vm_link, None).await?;
    assert_eq!(unauth.0, StatusCode::UNAUTHORIZED);
    assert_eq!(cache_control(&unauth.1), Some("no-store"));
    let malformed = "/api/v1/sync/conflicts/object-link?object_type=dcim.site&object_id=not-a-uuid";
    let invalid = response_headers(app, malformed, Some(admin)).await?;
    assert_eq!(invalid.0, StatusCode::BAD_REQUEST);
    assert_eq!(cache_control(&invalid.1), Some("no-store"));
    let (status, body) = request(app, "GET", &vm_link, None, Some(admin)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&body)?,
        json!({"provider_id":transport,"conflict_id":conflict})
    );
    let (status, headers) = response_headers(app, &vm_link, Some(admin)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cache_control(&headers), Some("no-store"));
    for uri in [&source_uri, &conflict_uri] {
        assert_eq!(
            request(app, "GET", uri, None, Some(admin)).await?.0,
            StatusCode::OK
        );
    }

    assert_eq!(
        request(app, "GET", &object_uri, None, Some(&hidden))
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    let (status, body) = request(app, "GET", &vm_link, None, Some(&hidden)).await?;
    assert_link_unavailable(status, &body)?;
    for (uri, expected) in [
        (&object_uri, StatusCode::OK),
        (&conflict_uri, StatusCode::OK),
        (&source_uri, StatusCode::FORBIDDEN),
    ] {
        assert_eq!(
            common::request_with_auth(app, "GET", uri, None, None, Some(bearer))
                .await?
                .0,
            expected
        );
    }
    let (status, body) =
        common::request_with_auth(app, "GET", &vm_link, None, None, Some(bearer)).await?;
    assert_link_unavailable(status, &body)?;

    for uri in [
        link_uri("dcim.site", site),
        link_uri("dcim.site", vm),
        link_uri("virtualization.virtualmachine", Uuid::now_v7()),
    ] {
        let (status, headers) = response_headers(app, &uri, Some(admin)).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(cache_control(&headers), Some("no-store"));
        let (status, body) = request(app, "GET", &uri, None, Some(admin)).await?;
        assert_link_unavailable(status, &body)?;
    }
    assert!(unresolved(pool, old_conflict).await?);
    assert_eq!(before, sync_snapshot().await?);

    // Same IDs and fingerprint, but a new slot revision: the old observation
    // must not identify the current binding even if it is still unresolved.
    sqlx::query("UPDATE sync_live_state SET sync_revision=sync_revision+1 WHERE domain_id=$1 AND local_id=$2")
        .bind(domain).bind(vm).execute(pool).await?;
    let (status, body) = request(app, "GET", &vm_link, None, Some(admin)).await?;
    assert_link_unavailable(status, &body)?;
    assert!(unresolved(pool, conflict).await?);
    isolated_app::shutdown(harness).await?;
    Ok(())
}
