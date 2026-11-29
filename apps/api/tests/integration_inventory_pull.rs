//! PIP-86 real-wire integration tests for the ordinary local-inventory pull.
//!
//! These tests exercise the production path end to end: a synthetic NetBox
//! HTTP fixture (built from the committed synthetic manifest
//! `tests/fixtures/netbox/inventory_pull_manifest.json`, never from a live
//! instance) is read over the wire by the real `NetboxInventorySource`, and the
//! real `LocalInventoryCatalog` writes the typed graph into PostgreSQL through
//! the immutable mapping configuration. One test drives the whole thing through
//! the actual HTTP API (`POST /api/v1/sync/jobs`) behind the app middleware and
//! login; the remaining tests pin the service directly so the transaction and
//! binding behaviour can be asserted without the request wrapper.
//!
//! The file name deliberately contains no `netbox`: the CI suite excludes
//! `netbox`-named integration binaries because they require a live NetBox
//! profile. These tests require only PostgreSQL, Redis and a loopback mock, so
//! they belong to the ordinary backend suite.
//!
//! Every test is `#[ignore]`d for the same reason as the rest of the
//! integration suites: they need the dev Postgres/Redis. Run with
//! `cargo test --test integration_inventory_pull -- --ignored`.
//!
//! No live credential is used or printed. The hardware case serves committed
//! complete serializer maps captured from a synthetic NetBox dataset unchanged.

mod common;
#[path = "fixtures/netbox/dataflow_schema.rs"]
mod dataflow_schema;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::extract::State as AxumState;
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

use piping_backend::app::AppState;
use piping_inventory_domain::shared::request_context::{RequestAuth, RequestContext};
use piping_backend::contexts::sync::application::lock::DomainLease;
use piping_backend::contexts::sync::application::PrincipalCommitAuthorisation;
use piping_backend::api::sync_helpers::build_inventory_pull_runner;
use piping_inventory_domain::secrets::application::{
    ApplySecretFieldIntentInput, SecretFieldIntent, SecretFieldIntentService,
};
use piping_inventory_domain::secrets::infrastructure::SqlxSecretRepository;
use piping_backend::contexts::sync::application::inventory_pull::{
    InventoryPullRunner, InventoryPullService,
};
use piping_backend::contexts::sync::application::pull_schedule::PullOccurrenceLease;
use piping_backend::contexts::sync::domain::absence::{
    ProviderGenerationBinding, SourceGeneration, SourceGenerationInputs,
};
use piping_backend::contexts::sync::domain::SYNC_PROVIDER_CONSUMER_TYPE;
use piping_backend::contexts::sync::domain::SYNC_PROVIDER_FIELD_KEY_API_TOKEN;
use piping_inventory_domain::secrets::application::consumer_type::SYNC_PROVIDER_OWNER_SCOPE_TYPE;
use piping_backend::contexts::sync::infrastructure::persistence::repositories::repository::ProviderRepository;
use piping_backend::contexts::sync::infrastructure::persistence::{
    PullSchedule, SqlxProviderRepository, SqlxPullScheduleRepository,
};
use piping_backend::contexts::sync::domain::inventory_export::digest;
use piping_backend::contexts::sync::domain::inventory_preflight::{Finding, FindingCode};
use piping_backend::contexts::sync::domain::inventory_sync::CommitOrigin;
use piping_backend::contexts::sync::domain::{
    AbsencePolicy, CommitPull, ConflictMode, EntityMapping, FieldMapping, InventoryCommitAuthorisation,
    InventoryEntity, LocalInventoryCatalogView, LocalInventoryTarget,
    MappingConfigDocument, MappingConfiguration, MappingConfigurationStatus, MappingDirection,
    MappingRef, MappingTarget, Provider, ProviderType, SourceEntity, SourceIdentity, SourceRecord,
    SourceSnapshot, SyncJob, SyncStatus, TypedInventoryBatch,
};
use piping_backend::contexts::sync::infrastructure::persistence::local_inventory_target::LocalInventoryCatalog;
use piping_backend::contexts::sync::infrastructure::persistence::local_inventory_target::assess_preparation;
use piping_backend::contexts::sync::infrastructure::persistence::{
    MappingConfigurationRepository, SqlxMappingConfigurationRepository,
};
use piping_backend::contexts::sync::infrastructure::providers::NetboxInventorySource;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::{DeviceRole, DeviceType};
use piping_inventory_domain::inventory::domain::dcim::mac_address::MacAddress;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::repository::{DeviceRoleRepository, DeviceTypeReadScope, DeviceTypeRepository};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::mac_address_repository::MacAddressRepository;
use piping_backend::integrations::netbox::{
    NetboxClient, NetboxRepository, NetboxResourceRegistry,
};

use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie, request,
    unique_suffix,
};

/// The committed synthetic source manifest. Mirrors the closed source census:
/// 26 approved resources, only the graph entities carry records.
const MANIFEST: &str = include_str!("fixtures/netbox/inventory_pull_manifest.json");

/// One loopback token for the mock; obvious placeholder, never a real secret.
const MOCK_TOKEN: &str = "synthetic-token";

type TestError = Box<dyn std::error::Error + Send + Sync>;
type TestResult = Result<(), TestError>;

fn inventory_pull_test_lock() -> &'static Arc<Mutex<()>> {
    static LOCK: OnceLock<Arc<Mutex<()>>> = OnceLock::new();
    LOCK.get_or_init(|| Arc::new(Mutex::new(())))
}

// ---------------------------------------------------------------------------
// Synthetic NetBox wire fixture
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MockCounters {
    data_get: AtomicUsize,
    schema_get: AtomicUsize,
    non_get: AtomicUsize,
}

struct MockState {
    counters: Arc<MockCounters>,
    records: Arc<Mutex<BTreeMap<String, Vec<Value>>>>,
    hidden_records: Mutex<BTreeMap<String, u64>>,
    paths: Mutex<Vec<String>>,
    schema: std::sync::RwLock<Value>,
    drift_count: AtomicBool,
}

/// A running synthetic NetBox endpoint plus its request ledger.
struct MockNetbox {
    base_url: String,
    suffix: String,
    state: Arc<MockState>,
}

impl MockNetbox {
    fn schema(&self) -> Value {
        self.state.schema.read().expect("mock schema lock").clone()
    }

    fn data_get_count(&self) -> usize {
        self.state.counters.data_get.load(Ordering::SeqCst)
    }

    fn schema_get_count(&self) -> usize {
        self.state.counters.schema_get.load(Ordering::SeqCst)
    }

    fn write_count(&self) -> usize {
        self.state.counters.non_get.load(Ordering::SeqCst)
    }

    async fn replace_records(&self, source_key: &str, records: Vec<Value>) {
        self.state
            .records
            .lock()
            .await
            .insert(source_key.to_string(), records);
    }

    async fn set_record_visibility(&self, source_key: &str, id: u64, visible: bool) {
        let mut hidden = self.state.hidden_records.lock().await;
        if visible {
            hidden.remove(source_key);
        } else {
            hidden.insert(source_key.to_string(), id);
        }
    }

    async fn records(&self, source_key: &str) -> Vec<Value> {
        self.state
            .records
            .lock()
            .await
            .get(source_key)
            .cloned()
            .unwrap_or_default()
    }

    async fn requested_paths(&self) -> Vec<String> {
        self.state.paths.lock().await.clone()
    }

    async fn requested(&self, path: &str) -> usize {
        self.state
            .paths
            .lock()
            .await
            .iter()
            .filter(|requested| requested.as_str() == path)
            .count()
    }
}

/// Append a per-test suffix to every `name`/`slug` value in the manifest so the
/// natural keys (`dcim_site.name`/`slug`, `dcim_manufacturer.name`/`slug`,
/// `inventory_tag.slug`) cannot collide with rows another suite or run left
/// behind. The `id` fields are untouched: the provider-scoped UUIDv5 binding,
/// not the natural key, is the identity the pull is allowed to trust.
fn suffix_natural_keys(value: &mut Value, suffix: &str) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if matches!(key.as_str(), "name" | "slug") {
                    if let Some(text) = child.as_str() {
                        let suffixed = format!("{text}-{suffix}");
                        *child = Value::String(suffixed);
                    } else {
                        suffix_natural_keys(child, suffix);
                    }
                } else {
                    suffix_natural_keys(child, suffix);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                suffix_natural_keys(item, suffix);
            }
        }
        _ => {}
    }
}

/// Declare the synthetic provider's lists and fields, including empty collections.
fn build_schema(manifest: &Value) -> Value {
    let mut paths = serde_json::Map::new();
    let mut schemas = serde_json::Map::new();
    if let Some(resources) = manifest.get("resources").and_then(Value::as_object) {
        for (key, entry) in resources {
            if let Some(path) = entry.get("api_path").and_then(Value::as_str) {
                paths.insert(
                    path.to_string(),
                    json!({
                        "get": {
                            "parameters": [
                                {"name": "ordering", "in": "query", "schema": {"type": "string"}},
                                {"name": "limit", "in": "query", "schema": {"type": "integer"}},
                                {"name": "offset", "in": "query", "schema": {"type": "integer"}}
                            ],
                            "responses": {
                                "200": {
                                    "description": "list",
                                    "content": { "application/json": { "schema": { "type": "object" } } }
                                }
                            }
                        }
                    }),
                );
                if let Some(entity) = InventoryEntity::from_source_key(key) {
                    let component = key.replace(['.', '-'], "_");
                    let fields: serde_json::Map<String, Value> = entity
                        .field_iter()
                        .map(|field| (fixture_source_field(entity, field.name()).into(), json!({})))
                        .collect();
                    schemas.insert(
                        component.clone(),
                        json!({"type":"object","properties":fields}),
                    );
                    paths.insert(
                        format!("{path}{{id}}/"),
                        json!({"get":{"responses":{"200":{
                            "description":"synthetic record",
                            "content":{"application/json":{"schema":{
                                "$ref":format!("#/components/schemas/{component}")
                            }}}
                        }}}}),
                    );
                }
            }
        }
    }
    json!({
        "openapi": "3.0.0",
        "info": { "title": "synthetic-pip86-source", "version": "0" },
        "paths": paths,
        "components": { "schemas": schemas }
    })
}

fn source_key_for_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/")?;
    if let Some(plugin) = rest.strip_prefix("plugins/data-flows/") {
        return Some(format!(
            "data-flows.{}",
            plugin.trim_end_matches('/').split('/').next()?
        ));
    }
    let mut segments = rest
        .trim_end_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty());
    let app = segments.next()?;
    let resource = segments.next()?;
    Some(format!("{app}.{resource}"))
}

async fn handle_schema(AxumState(state): AxumState<Arc<MockState>>) -> impl IntoResponse {
    state.counters.schema_get.fetch_add(1, Ordering::SeqCst);
    axum::Json(state.schema.read().expect("mock schema lock").clone())
}

/// Any non-schema request. GET serves the paginated synthetic page; every write
/// verb is recorded and refused, so any attempted POST/PATCH/DELETE shows up in
/// the ledger even though it would fail server-side too.
async fn handle_any(
    AxumState(state): AxumState<Arc<MockState>>,
    method: Method,
    uri: Uri,
) -> Response {
    match method {
        Method::GET => {
            state.counters.data_get.fetch_add(1, Ordering::SeqCst);
            state.paths.lock().await.push(uri.path().to_string());
            let mut records = match source_key_for_path(uri.path()) {
                Some(key) => {
                    let mut visible = state
                        .records
                        .lock()
                        .await
                        .get(&key)
                        .cloned()
                        .unwrap_or_default();
                    if let Some(id) = state.hidden_records.lock().await.get(&key) {
                        visible.retain(|record| record["id"].as_u64() != Some(*id));
                    }
                    visible
                }
                None => Vec::new(),
            };
            let parameters: BTreeMap<_, _> = uri
                .query()
                .unwrap_or_default()
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .collect();
            let limit = parameters
                .get("limit")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(100);
            let offset = parameters
                .get("offset")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            let count = records.len();
            if parameters.get("ordering") == Some(&"id") {
                records.sort_by_key(|record| record["id"].as_u64().unwrap_or(0));
            } else if count > 100 {
                // Simulate a database choosing a different order among equal names.
                records.rotate_left(offset % count);
            }
            let page: Vec<_> = records.into_iter().skip(offset).take(limit).collect();
            let reported_count =
                count + usize::from(offset > 0 && state.drift_count.load(Ordering::SeqCst));
            axum::Json(json!({
                "count": reported_count,
                "results": page,
                "next": null,
                "previous": null
            }))
            .into_response()
        }
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE => {
            (StatusCode::FORBIDDEN, "source is read-only").into_response()
        }
        _ => (StatusCode::METHOD_NOT_ALLOWED, "unsupported").into_response(),
    }
}

/// The base synthetic manifest with per-test natural keys. The `id` fields are
/// untouched: the provider-scoped UUIDv5 binding, not the natural key, is the
/// identity the pull is allowed to trust.
fn synthetic_manifest(suffix: &str) -> Result<Value, TestError> {
    let mut manifest: Value = serde_json::from_str(MANIFEST)?;
    suffix_natural_keys(&mut manifest, suffix);
    let field_name = format!("owner_team_{}", suffix.replace('-', "_"));
    manifest["resources"]["extras.custom-fields"]["records"][0]["name"] = json!(field_name);
    for resource in manifest["resources"]
        .as_object_mut()
        .ok_or("resources missing")?
        .values_mut()
    {
        for record in resource["records"]
            .as_array_mut()
            .ok_or("records missing")?
        {
            if let Some(fields) = record
                .get_mut("custom_fields")
                .and_then(Value::as_object_mut)
                && let Some(value) = fields.remove("owner_team")
            {
                fields.insert(field_name.clone(), value);
            }
        }
    }
    Ok(manifest)
}

async fn spawn_mock_netbox() -> Result<MockNetbox, TestError> {
    let suffix = unique_suffix();
    let manifest = synthetic_manifest(&suffix)?;
    spawn_mock_manifest(&manifest, suffix).await
}

async fn audit_mock_methods(
    AxumState(state): AxumState<Arc<MockState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if request.method() != Method::GET {
        state.counters.non_get.fetch_add(1, Ordering::SeqCst);
    }
    next.run(request).await
}

async fn spawn_mock_manifest(manifest: &Value, suffix: String) -> Result<MockNetbox, TestError> {
    let mut records = BTreeMap::new();
    if let Some(resources) = manifest.get("resources").and_then(Value::as_object) {
        for (key, entry) in resources {
            records.insert(
                key.clone(),
                entry
                    .get("records")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
        }
    }
    let schema = build_schema(manifest);

    let state = Arc::new(MockState {
        counters: Arc::new(MockCounters::default()),
        records: Arc::new(Mutex::new(records)),
        hidden_records: Mutex::new(BTreeMap::new()),
        paths: Mutex::new(Vec::new()),
        schema: std::sync::RwLock::new(schema),
        drift_count: AtomicBool::new(false),
    });
    let app = Router::new()
        .route("/api/schema/", get(handle_schema))
        .fallback(handle_any)
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            audit_mock_methods,
        ));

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
        suffix,
        state,
    })
}

// ---------------------------------------------------------------------------
// Mapping configuration + field catalogue
// ---------------------------------------------------------------------------

fn source_entity_keys(manifest: &Value) -> Vec<String> {
    manifest
        .get("resources")
        .and_then(Value::as_object)
        .map(|resources| resources.keys().cloned().collect())
        .unwrap_or_default()
}

fn fixture_source_field(entity: InventoryEntity, field: &'static str) -> &'static str {
    if entity == InventoryEntity::Service && field == "parent" {
        "parent_object_id"
    } else {
        field
    }
}

fn fixture_mapping_document(
    manifest: &Value,
    provider_id: Uuid,
    direction: MappingDirection,
    target: MappingTarget,
    conflict_mode: ConflictMode,
) -> Result<MappingConfigDocument, TestError> {
    let logical_id = Uuid::now_v7();
    let mut entity_mappings = Vec::new();
    for source_key in source_entity_keys(manifest) {
        let entity = InventoryEntity::from_source_key(&source_key)
            .ok_or_else(|| format!("unknown source entity in fixture: {source_key}"))?;
        entity_mappings.push(EntityMapping {
            id: Uuid::now_v7(),
            mapping_config_logical_id: logical_id,
            mapping_config_version_id: 1,
            source_entity: source_key.clone(),
            target_entity: entity.target_key(),
            enabled: true,
            created_at: Utc::now(),
        });
    }

    let mut field_mappings = Vec::new();
    for mapping in &entity_mappings {
        let entity = InventoryEntity::from_source_key(&mapping.source_entity)
            .ok_or("unknown fixture entity")?;
        for field in entity.field_iter() {
            let target_field = field.name();
            if entity == InventoryEntity::AddressGroup && target_field == "tenant" {
                // The ObjectAlias source serializer does not provide tenant.
                continue;
            }
            let source_field = fixture_source_field(entity, target_field);
            field_mappings.push(FieldMapping {
                id: Uuid::now_v7(),
                entity_mapping_id: mapping.id,
                source_field: source_field.to_string(),
                target_field: target_field.to_string(),
                forward_transform_json: json!({
                    "op": "identity",
                    "args": [{ "field": source_field }]
                }),
                reverse_transform_json: None,
                round_trip_critical: false,
                created_at: Utc::now(),
            });
        }
    }

    Ok(MappingConfigDocument {
        absence_policy: Default::default(),
        selection: None,
        reference: MappingRef::new(logical_id, 1),
        name: format!("local-inventory-pull-{}", unique_suffix()),
        description: None,
        source_provider_id: provider_id,
        source_domain_id: provider_id,
        target,
        status: MappingConfigurationStatus::Active,
        direction,
        conflict_mode,
        created_by: None,
        created_at: Utc::now(),
        retired_at: None,
        entity_mappings,
        field_mappings,
    })
}

/// Insert the same full-catalog identity mapping exercised by the pure tests.
async fn seed_mapping_config(
    repository: &SqlxMappingConfigurationRepository,
    manifest: &Value,
    provider_id: Uuid,
    direction: MappingDirection,
    target: MappingTarget,
    conflict_mode: ConflictMode,
) -> Result<MappingRef, TestError> {
    let document =
        fixture_mapping_document(manifest, provider_id, direction, target, conflict_mode)?;
    persist_mapping_config(repository, &document).await
}

/// The same mapping, pinned to a durable domain that differs from the transport
/// delivering it: bindings and planned rows are keyed by the domain.
async fn seed_mapping_config_on_domain(
    repository: &SqlxMappingConfigurationRepository,
    manifest: &Value,
    provider_id: Uuid,
    source_domain_id: Uuid,
    direction: MappingDirection,
    target: MappingTarget,
    conflict_mode: ConflictMode,
) -> Result<MappingRef, TestError> {
    let mut document =
        fixture_mapping_document(manifest, provider_id, direction, target, conflict_mode)?;
    document.source_domain_id = source_domain_id;
    persist_mapping_config(repository, &document).await
}

async fn persist_mapping_config(
    repository: &SqlxMappingConfigurationRepository,
    document: &MappingConfigDocument,
) -> Result<MappingRef, TestError> {
    let configuration = MappingConfiguration {
        absence_policy: document.absence_policy,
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
    repository
        .insert_new_version(
            &configuration,
            &document.entity_mappings,
            &document.field_mappings,
        )
        .await?;
    Ok(document.reference)
}

fn fixture_snapshot(manifest: &Value, provider_id: Uuid) -> Result<SourceSnapshot, TestError> {
    let mut records = Vec::new();
    for (key, resource) in manifest["resources"]
        .as_object()
        .ok_or("fixture resources missing")?
    {
        for value in resource["records"]
            .as_array()
            .ok_or("fixture records missing")?
        {
            let id = value["id"].as_u64().ok_or("fixture id missing")?;
            records.push(SourceRecord::new(
                SourceIdentity::new(provider_id, SourceEntity::new(key)?, id.to_string())?,
                value
                    .as_object()
                    .ok_or("fixture record is not an object")?
                    .clone(),
            ));
        }
    }
    Ok(SourceSnapshot {
        coverage: None,
        records,
    })
}

fn pull_validation_findings(error: &AppError, code: &str) -> Vec<Finding> {
    let AppError::Validation(message) = error else {
        panic!("expected structured validation error");
    };
    let report: Value = serde_json::from_str(message).expect("structured pull validation report");
    assert_eq!(report["code"].as_str(), Some(code));
    serde_json::from_value(report["findings"].clone()).expect("typed safe pull findings")
}

#[test]
fn committed_manifest_prepares_with_the_seed_mapping_document() -> TestResult {
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let provider = Uuid::from_u128(1);
    let config = fixture_mapping_document(
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )?;
    let snapshot = fixture_snapshot(&manifest, provider)?;
    let assessment = assess_preparation(&config, &snapshot);
    assert!(
        assessment.findings.is_empty(),
        "committed manifest preparation findings: {:?}",
        assessment.findings
    );
    assert!(assessment.analysis_complete);
    let batch = assessment
        .batch
        .expect("full graph must remain write-eligible");
    assert_eq!(batch.extracted_count(), snapshot.records.len() as u64);
    assert_eq!(
        batch.rows().len(),
        snapshot
            .records
            .iter()
            .filter(|record| record.entity().as_str() != "extras.tagged-objects")
            .count()
    );
    Ok(())
}

#[test]
fn committed_service_parent_is_validated_and_populated_unsupported_data_still_blocks() -> TestResult
{
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let provider = Uuid::from_u128(1);
    let config = fixture_mapping_document(
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )?;
    let original = fixture_snapshot(&manifest, provider)?;
    for (field, value, code, path) in [
        (
            "parent_object_id",
            Value::Null,
            FindingCode::FieldValueInvalid,
            "parent",
        ),
        (
            "parent_object_type",
            json!("CANARY-private-type"),
            FindingCode::FieldValueInvalid,
            "parent",
        ),
        (
            "owner",
            json!({"id": 1}),
            FindingCode::FieldUnsupported,
            "owner",
        ),
        (
            "ipaddresses",
            json!([{ "id": 1 }]),
            FindingCode::FieldUnsupported,
            "ipaddresses",
        ),
    ] {
        let mut snapshot = original.clone();
        snapshot
            .records
            .iter_mut()
            .find(|record| record.entity().as_str() == "ipam.services")
            .ok_or("fixture service missing")?
            .fields
            .insert(field.into(), value);
        let assessment = assess_preparation(&config, &snapshot);
        assert!(assessment.batch.is_none());
        assert!(
            assessment
                .findings
                .iter()
                .any(|finding| finding.code == code
                    && finding.entity.as_deref() == Some("ipam.services")
                    && finding.field_path.as_deref() == Some(path))
        );
        assert!(!serde_json::to_string(&assessment.findings)?.contains("CANARY"));
    }
    let mut missing_mapping = config;
    let service_mapping = missing_mapping
        .entity_mappings
        .iter()
        .find(|mapping| mapping.source_entity == "ipam.services")
        .ok_or("fixture service mapping missing")?
        .id;
    missing_mapping.field_mappings.retain(|field| {
        field.entity_mapping_id != service_mapping || field.target_field != "parent"
    });
    let assessment = assess_preparation(&missing_mapping, &original);
    assert!(assessment.batch.is_none());
    assert!(
        assessment
            .findings
            .iter()
            .any(|finding| finding.code == FindingCode::FieldMappingMissing
                && finding.entity.as_deref() == Some("ipam.services")
                && finding.field_path.as_deref() == Some("parent"))
    );
    Ok(())
}

#[test]
fn committed_mac_and_ip_discriminators_are_consumed_by_the_generic_reference_binder() -> TestResult
{
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let provider = Uuid::from_u128(1);
    let config = fixture_mapping_document(
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )?;
    let original = fixture_snapshot(&manifest, provider)?;
    assert!(assess_preparation(&config, &original).batch.is_some());
    for entity in ["dcim.mac-addresses", "ipam.ip-addresses"] {
        for token in [
            None,
            Some(json!("CANARY-private-type")),
            Some(json!("dcim.site")),
        ] {
            let mut snapshot = original.clone();
            let record = snapshot
                .records
                .iter_mut()
                .find(|record| record.entity().as_str() == entity)
                .ok_or("fixture generic-reference record missing")?;
            if let Some(token) = token {
                record.fields.insert("assigned_object_type".into(), token);
            } else {
                record.fields.remove("assigned_object_type");
            }
            let assessment = assess_preparation(&config, &snapshot);
            assert!(assessment.batch.is_none());
            assert!(
                assessment
                    .findings
                    .iter()
                    .any(|finding| finding.code == FindingCode::FieldValueInvalid
                        && finding.entity.as_deref() == Some(entity)
                        && finding.field_path.as_deref() == Some("assigned_object"))
            );
            assert!(
                !assessment
                    .findings
                    .iter()
                    .any(|finding| finding.code == FindingCode::FieldUnsupported
                        && finding.entity.as_deref() == Some(entity)
                        && finding.field_path.as_deref() == Some("assigned_object_type"))
            );
            assert!(!serde_json::to_string(&assessment.findings)?.contains("CANARY"));
        }
    }
    Ok(())
}

/// Create a dedicated transport and its durable domain through the canonical
/// write path so a direct-service test owns its own binding namespace and job
/// history, independent of the shared test provider. The direct source is built
/// against the mock explicitly, so the row's config is intentionally empty.
async fn seed_provider_row(pool: &sqlx::PgPool) -> Result<Uuid, TestError> {
    let provider_id = Uuid::now_v7();
    SqlxProviderRepository::new(pool.clone())
        .create(Provider {
            id: provider_id,
            domain_id: provider_id,
            name: format!("pip86-direct-{}", unique_suffix()),
            provider_type: ProviderType::Netbox,
            config: json!({}),
            is_enabled: true,
        })
        .await?;
    Ok(provider_id)
}

/// One data-flow record that owns selector storage. The selector set stays empty:
/// the owner lock covers the planned flow row itself, so the binding identity is
/// what this fixture isolates.
fn selector_owner_flow(suffix: &str, id: u64) -> Value {
    // Canonical `inventory_dataflow` row: `status` is the persisted enum
    // (`draft|active|disabled`), `protocol` maps to `transport`, and both port
    // arrays are nullable — an empty array violates their cardinality check.
    json!({
        "id": id,
        "name": format!("selector-owner-{suffix}-{id}"),
        "description": "",
        "comments": "",
        "status": "active",
        "protocol": "tcp",
        "source_ports": null,
        "destination_ports": null,
        "application": null,
        "group": null,
        "tenant": null,
        "owner": null,
        "sources": [],
        "destinations": [],
        "tags": []
    })
}

async fn run_pull_direct(
    state: &AppState,
    mock: &MockNetbox,
    provider_id: Uuid,
    reference: &MappingRef,
) -> Result<SyncJob, AppError> {
    let admin_user_id: Uuid =
        sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
            .bind(TEST_ADMIN_USERNAME)
            .fetch_one(&state.db_pool)
            .await?;
    let request_context = RequestContext::new(
        Some(admin_user_id),
        "session".to_string(),
        None,
        Uuid::now_v7().to_string(),
        RequestAuth::default(),
    );
    run_pull_direct_as(state, mock, provider_id, reference, request_context).await
}

async fn run_pull_direct_as(
    state: &AppState,
    mock: &MockNetbox,
    provider_id: Uuid,
    reference: &MappingRef,
    request_context: RequestContext,
) -> Result<SyncJob, AppError> {
    let target = LocalInventoryCatalog::new(state.db_pool.clone());
    let approved: Vec<SourceEntity> = target
        .resources()
        .into_iter()
        .map(|resource| resource.source_entity)
        .collect();
    run_pull_direct_sources_as(
        state,
        mock,
        provider_id,
        reference,
        approved,
        request_context,
    )
    .await
}

async fn run_pull_direct_sources_as(
    state: &AppState,
    mock: &MockNetbox,
    provider_id: Uuid,
    reference: &MappingRef,
    approved: Vec<SourceEntity>,
    request_context: RequestContext,
) -> Result<SyncJob, AppError> {
    let target = LocalInventoryCatalog::new(state.db_pool.clone());
    let registry = Arc::new(NetboxResourceRegistry::from_schema(mock.schema().clone())?);
    let client = NetboxClient::new(mock.base_url.clone(), MOCK_TOKEN.to_string())?;
    let repository = NetboxRepository::new(client, registry.clone());
    let source = NetboxInventorySource::new(repository, &registry, provider_id, approved, 100)?;
    let service = InventoryPullService::new(
        state.repositories.sync_mapping_configurations.clone(),
        state.repositories.sync_jobs.clone(),
        source,
        target,
        state.redis.clone(),
        60,
        state.services.principal_authority.clone(),
    );
    service
        .run(provider_id, &reference.to_wire(), request_context)
        .await
}

// ---------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------

async fn create_provider_via_api(
    router: &Router,
    cookie: &str,
    base_url: &str,
) -> Result<Uuid, TestError> {
    create_provider_via_api_with_page_size(router, cookie, base_url, 100).await
}

/// Same provider, with an explicit source page size so a bounded workload spans
/// several real HTTP pages.
async fn create_provider_via_api_with_page_size(
    router: &Router,
    cookie: &str,
    base_url: &str,
    page_size: usize,
) -> Result<Uuid, TestError> {
    let body = json!({
        "name": format!("pip86-{}", unique_suffix()),
        "provider_type": "netbox",
        "is_enabled": true,
        "bootstrap": false,
        "config": {
            "base_url": base_url,
            "api_token": MOCK_TOKEN,
            "page_size": page_size
            , "sync_mode": "pull_only"
        }
    })
    .to_string();
    let (status, bytes) = request(
        router,
        "POST",
        "/api/v1/providers",
        Some(&body),
        Some(cookie),
    )
    .await?;
    if status != StatusCode::CREATED {
        // Provider responses can carry credentials; report only the status.
        return Err(format!("provider create returned {status}").into());
    }
    let response: Value = serde_json::from_slice(&bytes)?;
    let id = response
        .get("id")
        .and_then(Value::as_str)
        .ok_or("provider create response has no id")?;
    Ok(Uuid::parse_str(id)?)
}

async fn login(router: &Router) -> Result<String, TestError> {
    login_and_get_cookie(router, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "test admin login failed".into())
}

async fn post_sync_job(
    router: &Router,
    cookie: &str,
    provider_id: Uuid,
    reference: &MappingRef,
) -> Result<(StatusCode, Value), TestError> {
    let body = json!({
        "provider_id": provider_id.to_string(),
        "mapping_version": reference.to_wire(),
    })
    .to_string();
    let (status, bytes) = request(
        router,
        "POST",
        "/api/v1/sync/jobs",
        Some(&body),
        Some(cookie),
    )
    .await?;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok((status, value))
}

/// An active local user sharing the fixture admin's credential hash, so the
/// production login path issues its session cookie.
async fn seed_restricted_user(
    pool: &sqlx::PgPool,
    prefix: &str,
) -> Result<(Uuid, String), TestError> {
    let user = Uuid::now_v7();
    let username = format!("{prefix}-user-{}", unique_suffix());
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
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    Ok((user, username))
}

async fn create_policy(router: &Router, admin: &str, body: Value) -> Result<Uuid, TestError> {
    let payload = serde_json::to_string(&body)?;
    let (status, bytes) = common::request_with_auth(
        router,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!(
            "policy create answered {status}: {}",
            String::from_utf8_lossy(&bytes)
        )
        .into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    let id = value["id"].as_str().ok_or("created policy id")?;
    Ok(Uuid::parse_str(id)?)
}

// ---------------------------------------------------------------------------
// Database assertions
// ---------------------------------------------------------------------------

async fn binding_local_id(
    pool: &sqlx::PgPool,
    provider_id: Uuid,
    source_entity: &str,
    external_id: &str,
) -> Result<Uuid, TestError> {
    let id = sqlx::query_scalar::<_, Uuid>(
        "SELECT local_id FROM sync_inventory_binding \
         WHERE domain_id = $1 AND source_entity = $2 AND external_id = $3",
    )
    .bind(provider_id)
    .bind(source_entity)
    .bind(external_id)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

async fn binding_count(pool: &sqlx::PgPool, provider_id: Uuid) -> Result<i64, TestError> {
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sync_inventory_binding WHERE domain_id = $1",
    )
    .bind(provider_id)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

async fn site_source_dates(
    pool: &sqlx::PgPool,
    provider_id: Uuid,
) -> Result<(Option<DateTime<Utc>>, Option<DateTime<Utc>>), TestError> {
    Ok(sqlx::query_as(
        "SELECT source_created_at, source_updated_at FROM sync_inventory_binding WHERE domain_id = $1 AND source_entity = 'dcim.sites' AND external_id = '1'",
    )
    .bind(provider_id)
    .fetch_one(pool)
    .await?)
}

async fn content_type_id(
    pool: &sqlx::PgPool,
    app_label: &str,
    model: &str,
) -> Result<Uuid, TestError> {
    let id = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM inventory_content_type WHERE app_label = $1 AND model = $2",
    )
    .bind(app_label)
    .bind(model)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

async fn completed_jobs(pool: &sqlx::PgPool, provider_id: Uuid) -> Result<i64, TestError> {
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sync_job WHERE provider_id = $1 AND status = 'completed'",
    )
    .bind(provider_id)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

async fn failed_jobs(pool: &sqlx::PgPool, provider_id: Uuid) -> Result<i64, TestError> {
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sync_job WHERE provider_id = $1 AND status = 'failed'",
    )
    .bind(provider_id)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

fn captured_hardware_manifest() -> Result<Value, TestError> {
    macro_rules! page {
        ($resource:literal) => {
            (
                $resource,
                include_str!(concat!(
                    "fixtures/netbox/captured-hardware-20261027/authentic/full-",
                    $resource,
                    "-page-0.json"
                )),
            )
        };
    }
    let pages = [
        page!("rack-groups"),
        page!("cable-bundles"),
        page!("module-bay-types"),
        page!("cooling-sources"),
        page!("cooling-feeds"),
        page!("cooling-intakes"),
        page!("cooling-outflows"),
        page!("cooling-intake-templates"),
        page!("cooling-outflow-templates"),
        page!("locations"),
        page!("racks"),
        page!("cables"),
        page!("module-types"),
        page!("module-bay-templates"),
        page!("module-bays"),
        page!("modules"),
        page!("interfaces"),
    ];
    let mut resources = serde_json::Map::new();
    let mut count = 0;
    for (resource, raw) in pages {
        let page: Value = serde_json::from_str(raw)?;
        let records = page["results"]
            .as_array()
            .ok_or("capture results missing")?;
        assert!(page["next"].is_null());
        assert_eq!(page["count"].as_u64(), Some(records.len() as u64));
        count += records.len();
        resources.insert(
            format!("dcim.{resource}"),
            json!({
                "api_path": format!("/api/dcim/{resource}/"), "records": records
            }),
        );
    }
    assert_eq!(resources.len(), 17);
    assert_eq!(count, 25);
    Ok(json!({"resources": resources}))
}

async fn bind_captured_prerequisite(
    pool: &sqlx::PgPool,
    provider: Uuid,
    entity: InventoryEntity,
    external_id: &Value,
    local_id: Uuid,
) -> TestResult {
    let external_id = external_id
        .as_u64()
        .ok_or("prerequisite source id missing")?
        .to_string();
    sqlx::query("INSERT INTO sync_inventory_binding (domain_id, source_entity, external_id, target_entity, local_id) VALUES ($1,$2,$3,$4,$5)")
        .bind(provider).bind(entity.source_key()).bind(external_id)
        .bind(entity.target_key()).bind(local_id).execute(pool).await?;
    Ok(())
}

/// Native prerequisite rows are fixtures, not a policy case: this
/// authorizer admits so the fixture keeps using the product's single writer.
struct FixtureAuthorizer;

impl piping_inventory_domain::inventory::application::InventoryMutationAuthorizer
    for FixtureAuthorizer
{
    fn authorize<'a>(
        &'a mut self,
        _connection: &'a mut sqlx::PgConnection,
        _action: piping_inventory_domain::access_control::domain::Action,
        _id: Uuid,
        _attributes: Value,
    ) -> futures_util::future::BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Native prerequisites, not an import of the incomplete prerequisite captures.
/// Only the site/manufacturer/device/MAC identities referenced by the unchanged
/// hardware maps are prebound. Roles and types are real native prerequisite rows;
/// no UUID stands in for a missing target. Region, tenant, platform and IP source
/// graphs are deliberately not claimed as imported or fabricated here.
async fn seed_captured_hardware_prerequisites(state: &AppState, provider: Uuid) -> TestResult {
    let sites: Value = serde_json::from_str(include_str!(
        "fixtures/netbox/captured-hardware-20261027/authentic/01-get-sites.json"
    ))?;
    let manufacturers: Value = serde_json::from_str(include_str!(
        "fixtures/netbox/captured-hardware-20261027/authentic/02-get-manufacturers.json"
    ))?;
    let devices: Value = serde_json::from_str(include_str!(
        "fixtures/netbox/captured-hardware-20261027/authentic/03-get-devices.json"
    ))?;
    for raw in sites["results"].as_array().ok_or("sites missing")? {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO dcim_site (id, name, slug, status, custom_field_data, facility, description, physical_address, shipping_address, comments) VALUES ($1, $2, $3, 'active', '{}'::jsonb, '', '', '', '', '')")
            .bind(id)
            .bind(raw["name"].as_str().ok_or("site name missing")?)
            .bind(raw["slug"].as_str().ok_or("site slug missing")?)
            .execute(&state.db_pool)
            .await?;
        bind_captured_prerequisite(
            &state.db_pool,
            provider,
            InventoryEntity::Site,
            &raw["id"],
            id,
        )
        .await?;
    }
    for raw in manufacturers["results"]
        .as_array()
        .ok_or("manufacturers missing")?
    {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO dcim_manufacturer (id, name, slug, description, comments, custom_field_data) VALUES ($1, $2, $3, '', '', '{}'::jsonb)",
        )
        .bind(id)
        .bind(raw["name"].as_str().ok_or("manufacturer name missing")?)
        .bind(raw["slug"].as_str().ok_or("manufacturer slug missing")?)
        .execute(&state.db_pool)
        .await?;
        bind_captured_prerequisite(
            &state.db_pool,
            provider,
            InventoryEntity::Manufacturer,
            &raw["id"],
            id,
        )
        .await?;
    }
    for raw in devices["results"].as_array().ok_or("devices missing")? {
        let role = DeviceRole {
            id: Uuid::now_v7(),
            name: raw["role"]["name"]
                .as_str()
                .ok_or("role name missing")?
                .into(),
            slug: Some(
                raw["role"]["slug"]
                    .as_str()
                    .ok_or("role slug missing")?
                    .into(),
            ),
            ..DeviceRole::default()
        };
        let mut authorizer = FixtureAuthorizer;
        state
            .repositories
            .device_roles
            .create(&role, Vec::new(), &mut authorizer)
            .await?;
        let manufacturer = binding_local_id(
            &state.db_pool,
            provider,
            "dcim.manufacturers",
            &raw["device_type"]["manufacturer"]["id"].to_string(),
        )
        .await?;
        let device_type = DeviceType {
            id: Uuid::now_v7(),
            manufacturer_id: manufacturer,
            model: raw["device_type"]["model"]
                .as_str()
                .ok_or("device model missing")?
                .into(),
            slug: raw["device_type"]["slug"]
                .as_str()
                .ok_or("device type slug missing")?
                .into(),
            u_height: 1.0,
            ..DeviceType::default()
        };
        // Fixture-only prerequisite seeding through the canonical writer; the
        // device type under test is the imported one below.
        let mut authorizer = FixtureAuthorizer;
        state
            .repositories
            .device_types
            .create(
                &device_type,
                Vec::new(),
                &DeviceTypeReadScope::default(),
                &mut authorizer,
            )
            .await?;
        let site = binding_local_id(
            &state.db_pool,
            provider,
            "dcim.sites",
            &raw["site"]["id"].to_string(),
        )
        .await?;
        let device_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO dcim_device (id, custom_field_data, name, status, site_id, role_id, \
             device_type_id, serial, comments, description, console_port_count, \
             console_server_port_count, power_port_count, power_outlet_count, interface_count, \
             front_port_count, rear_port_count, device_bay_count, module_bay_count, \
             inventory_item_count) \
             VALUES ($1, '{}'::jsonb, $2, 'active', $3, $4, $5, '', '', '', \
                     0, 0, 0, 0, 0, 0, 0, 0, 0, 0)",
        )
        .bind(device_id)
        .bind(raw["name"].as_str().ok_or("device name missing")?)
        .bind(site)
        .bind(role.id)
        .bind(device_type.id)
        .execute(&state.db_pool)
        .await?;
        bind_captured_prerequisite(
            &state.db_pool,
            provider,
            InventoryEntity::Device,
            &raw["id"],
            device_id,
        )
        .await?;
    }
    let manifest = captured_hardware_manifest()?;
    for raw in manifest["resources"]["dcim.interfaces"]["records"]
        .as_array()
        .ok_or("interfaces missing")?
    {
        let source = &raw["primary_mac_address"];
        let mac = MacAddress {
            id: Uuid::now_v7(),
            mac_address: source["mac_address"].as_str().ok_or("MAC missing")?.into(),
            ..MacAddress::default()
        };
        state
            .repositories
            .mac_addresses
            .create(&mac, &mut FixtureAuthorizer)
            .await?;
        bind_captured_prerequisite(
            &state.db_pool,
            provider,
            InventoryEntity::MacAddress,
            &source["id"],
            mac.id,
        )
        .await?;
    }
    Ok(())
}

async fn captured_native_rows(pool: &sqlx::PgPool, manifest: &Value) -> Result<Value, TestError> {
    let mut rows = serde_json::Map::new();
    for key in source_entity_keys(manifest) {
        let entity = InventoryEntity::from_source_key(&key).ok_or("unknown captured model")?;
        let table = entity.table().ok_or("captured model has no table")?;
        // Table names come only from the production closed entity catalogue.
        let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(
            "SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY id), '[]'::jsonb) FROM ",
        );
        query.push(table).push(" t");
        rows.insert(
            key,
            query.build_query_scalar::<Value>().fetch_one(pool).await?,
        );
    }
    Ok(Value::Object(rows))
}

async fn assert_captured_hardware_rows(
    pool: &sqlx::PgPool,
    provider: Uuid,
    manifest: &Value,
) -> TestResult {
    for key in source_entity_keys(manifest) {
        let entity = InventoryEntity::from_source_key(&key).ok_or("unknown captured entity")?;
        let table = entity.table().ok_or("captured table missing")?;
        let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT COUNT(*) FROM ");
        query.push(table);
        let count: i64 = query.build_query_scalar().fetch_one(pool).await?;
        assert_eq!(
            Some(count as u64),
            manifest["resources"][&key]["records"]
                .as_array()
                .map(|rows| rows.len() as u64),
            "{key} must not materialize extra unbound rows"
        );
        for raw in manifest["resources"][&key]["records"]
            .as_array()
            .ok_or("captured records missing")?
        {
            let external_id = raw["id"].to_string();
            let id = binding_local_id(pool, provider, &key, &external_id).await?;
            let mut query =
                sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT EXISTS(SELECT 1 FROM ");
            query.push(table).push(" WHERE id=$1)");
            assert!(
                query
                    .build_query_scalar::<bool>()
                    .bind(id)
                    .fetch_one(pool)
                    .await?,
                "bound {key} row missing"
            );
            let (created, updated, target): (Option<DateTime<Utc>>, Option<DateTime<Utc>>, String) = sqlx::query_as("SELECT source_created_at, source_updated_at, target_entity FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity=$2 AND external_id=$3")
                .bind(provider).bind(&key).bind(&external_id).fetch_one(pool).await?;
            assert_eq!(target, entity.target_key());
            assert_eq!(
                created,
                Some(
                    raw["created"]
                        .as_str()
                        .ok_or("created missing")?
                        .parse::<DateTime<Utc>>()?
                )
            );
            assert_eq!(
                updated,
                Some(
                    raw["last_updated"]
                        .as_str()
                        .ok_or("updated missing")?
                        .parse::<DateTime<Utc>>()?
                )
            );
            for name in [
                "cooling_capacity",
                "diameter",
                "max_flow",
                "length",
                "weight",
                "max_weight",
                "mtu",
                "speed",
                "rf_channel_frequency",
                "rf_channel_width",
            ] {
                if let Some(value) = raw.get(name) {
                    let field = entity
                        .field(name)
                        .ok_or("captured measurement is not supported")?;
                    let column = field.column();
                    let expected = (!value.is_null()).then(|| value.to_string());
                    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT ");
                    query
                        .push(column)
                        .push(" IS NOT DISTINCT FROM $2::text::numeric FROM ")
                        .push(table)
                        .push(" WHERE id=$1");
                    let exact: bool = query
                        .build_query_scalar()
                        .bind(id)
                        .bind(expected)
                        .fetch_one(pool)
                        .await?;
                    assert!(
                        exact,
                        "{key}.{name} must preserve its exact captured measurement/null"
                    );
                }
            }
            for name in [
                "diameter_unit",
                "max_flow_unit",
                "length_unit",
                "weight_unit",
            ] {
                if let Some(value) = raw.get(name) {
                    let column = entity
                        .field(name)
                        .ok_or("captured unit is not supported")?
                        .column();
                    let expected = value.get("value").unwrap_or(value).as_str();
                    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT ");
                    query
                        .push(column)
                        .push(" IS NOT DISTINCT FROM $2::text FROM ")
                        .push(table)
                        .push(" WHERE id=$1");
                    assert!(
                        query
                            .build_query_scalar::<bool>()
                            .bind(id)
                            .bind(expected)
                            .fetch_one(pool)
                            .await?,
                        "{key}.{name} must preserve the captured unit"
                    );
                }
            }
        }
    }
    let cable = binding_local_id(pool, provider, "dcim.cables", "1").await?;
    for (external, side) in [("2", "A"), ("3", "B")] {
        let interface = binding_local_id(pool, provider, "dcim.interfaces", external).await?;
        let actual: (Option<Uuid>, Option<String>) =
            sqlx::query_as("SELECT cable_id, cable_end FROM dcim_interface WHERE id=$1")
                .bind(interface)
                .fetch_one(pool)
                .await?;
        assert_eq!(actual, (Some(cable), Some(side.into())));
    }
    let module_type = binding_local_id(pool, provider, "dcim.module-types", "1").await?;
    let actual: (Option<chrono::NaiveDate>, Option<Value>) =
        sqlx::query_as("SELECT end_of_life, attribute_data FROM dcim_moduletype WHERE id=$1")
            .bind(module_type)
            .fetch_one(pool)
            .await?;
    assert_eq!(
        actual,
        (
            Some(chrono::NaiveDate::from_ymd_opt(2030, 2, 28).ok_or("invalid expected date")?),
            None
        )
    );
    for (external, bays) in [("1", 2_i64), ("2", 0_i64)] {
        let device = binding_local_id(pool, provider, "dcim.devices", external).await?;
        let counts: (i64, i64) =
            sqlx::query_as("SELECT interface_count, module_bay_count FROM dcim_device WHERE id=$1")
                .bind(device)
                .fetch_one(pool)
                .await?;
        assert_eq!(
            counts,
            (2, bays),
            "native counts must describe the actual imported graph"
        );
    }
    Ok(())
}

/// The unmodified 17-model/25-record cohort crosses the authenticated API and
/// production source/target. A deferred native database fault fires at COMMIT,
/// after row writes, tree/count rebuilds and the tentative Completed update.
#[tokio::test]
#[ignore = "requires fresh owned PostgreSQL and Redis; Main owns fixture provisioning and execution"]
async fn authenticated_captured_hardware_pull_commits_and_rolls_back_atomically() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let harness = isolated_app::harness("captured_hardware_atomic", 14).await?;
    let state = harness.state.clone();
    let manifest = captured_hardware_manifest()?;
    let empty = captured_native_rows(&state.db_pool, &manifest).await?;
    assert!(
        empty
            .as_object()
            .ok_or("native rows missing")?
            .values()
            .all(|rows| rows == &json!([])),
        "captured acceptance requires a fresh owned hardware target"
    );
    let mut wire_manifest = manifest.clone();
    // The production adapter requires the whole approved registry. Unselected
    // models are advertised as empty, never replaced by prerequisite captures.
    for resource in LocalInventoryCatalog::new(state.db_pool.clone()).resources() {
        let key = resource.source_entity.as_str();
        wire_manifest["resources"]
            .as_object_mut()
            .ok_or("resources missing")?
            .entry(key.to_string())
            .or_insert_with(|| {
                json!({
                    "api_path": format!("/api/{}/", key.replace('.', "/")), "records": []
                })
            });
    }
    let mock = spawn_mock_manifest(&wire_manifest, unique_suffix()).await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    seed_captured_hardware_prerequisites(&state, provider).await?;
    let prerequisite_bindings = binding_count(&state.db_pool, provider).await?;
    assert_eq!(prerequisite_bindings, 10);
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &wire_manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let before_devices: Value =
        sqlx::query_scalar("SELECT jsonb_agg(to_jsonb(d) ORDER BY id) FROM dcim_device d")
            .fetch_one(&state.db_pool)
            .await?;
    let fault = format!("captured_hardware_fault_{}", Uuid::now_v7().simple());
    let sequence = format!("{fault}_seen");
    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("CREATE SEQUENCE ");
    query.push(&sequence);
    query.build().execute(&state.db_pool).await?;
    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("CREATE FUNCTION ");
    query.push(&fault).push("() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM nextval('").push(&sequence).push("'); RAISE EXCEPTION 'captured hardware deferred target failure' USING ERRCODE = '23514'; END $$");
    query.build().execute(&state.db_pool).await?;
    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("CREATE CONSTRAINT TRIGGER ");
    query.push(&fault).push(" AFTER INSERT ON dcim_interface DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION ").push(&fault).push("()");
    query.build().execute(&state.db_pool).await?;
    let failed = tokio::time::timeout(
        Duration::from_secs(60),
        post_sync_job(&router, &cookie, provider, &reference),
    )
    .await;
    // Remove only this test's fault even when the API operation returns an error.
    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("DROP TRIGGER ");
    query.push(&fault).push(" ON dcim_interface");
    query.build().execute(&state.db_pool).await?;
    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("DROP FUNCTION ");
    query.push(&fault).push("()");
    query.build().execute(&state.db_pool).await?;
    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT is_called FROM ");
    query.push(&sequence);
    let fired: bool = query.build_query_scalar().fetch_one(&state.db_pool).await?;
    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("DROP SEQUENCE ");
    query.push(&sequence);
    query.build().execute(&state.db_pool).await?;
    let (status, body) = failed.map_err(|_| "captured failed job timed out")??;
    // The REST validation message may contain a structured preflight report.
    // Print only its typed finding codes and catalog-owned (or hashed) paths;
    // never print the response message or source records.
    let report = body["message"]
        .as_str()
        .and_then(|message| serde_json::from_str::<Value>(message).ok());
    let stage = match report.as_ref().and_then(|report| report["code"].as_str()) {
        Some("inventory_preflight:preparation_blocked") => "preparation_blocked",
        Some("inventory_preflight:target_graph_blocked") => "target_graph_blocked",
        _ => "other or absent",
    };
    let findings: Vec<_> = report
        .and_then(|report| serde_json::from_value::<Vec<Finding>>(report["findings"].clone()).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|finding| (finding.code, finding.field_path))
        .collect();
    let code = match body["code"].as_str() {
        Some("VALIDATION_ERROR") => "VALIDATION_ERROR",
        Some("DATABASE_ERROR") => "DATABASE_ERROR",
        Some("AUTH_ERROR") => "AUTH_ERROR",
        Some("FORBIDDEN") => "FORBIDDEN",
        Some("INTERNAL_ERROR") => "INTERNAL_ERROR",
        _ => "other or absent",
    };
    assert!(
        fired,
        "the failure must reach deferred target COMMIT, not stop in preparation; HTTP status: {status}, code: {code}, stage: {stage}, findings: {findings:?}"
    );
    assert!(status.is_server_error());
    assert_ne!(body["status"].as_str(), Some("completed"));
    assert_eq!(
        captured_native_rows(&state.db_pool, &manifest).await?,
        empty
    );
    let after_devices: Value =
        sqlx::query_scalar("SELECT jsonb_agg(to_jsonb(d) ORDER BY id) FROM dcim_device d")
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        after_devices, before_devices,
        "derived prerequisite counts must roll back too"
    );
    assert_eq!(
        binding_count(&state.db_pool, provider).await?,
        prerequisite_bindings
    );
    assert_eq!(completed_jobs(&state.db_pool, provider).await?, 0);
    assert_eq!(failed_jobs(&state.db_pool, provider).await?, 1);
    let proof_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_ownership WHERE source_provider_id=$1",
    )
    .bind(provider)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(
        proof_count, 0,
        "deferred native failure must roll back proofs"
    );

    let mut first_ids = None;
    for expected_completed in 1..=2 {
        let (status, body) = tokio::time::timeout(
            Duration::from_secs(60),
            post_sync_job(&router, &cookie, provider, &reference),
        )
        .await
        .map_err(|_| "captured positive job timed out")??;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "completed");
        assert_eq!(body["stats"]["extracted"], 25);
        assert_eq!(body["stats"]["committed"], 25);
        assert_eq!(
            binding_count(&state.db_pool, provider).await?,
            prerequisite_bindings + 25
        );
        assert_eq!(
            completed_jobs(&state.db_pool, provider).await?,
            expected_completed
        );
        assert_captured_hardware_rows(&state.db_pool, provider, &manifest).await?;
        let ids: Value = sqlx::query_scalar("SELECT jsonb_agg(jsonb_build_array(source_entity,external_id,target_entity,local_id) ORDER BY source_entity,external_id,target_entity) FROM sync_inventory_binding WHERE domain_id=$1")
            .bind(provider).fetch_one(&state.db_pool).await?;
        if let Some(original) = &first_ids {
            assert_eq!(
                &ids, original,
                "rerun must reuse every provider-qualified identity"
            );
        } else {
            first_ids = Some(ids);
        }
    }

    let cable = binding_local_id(&state.db_pool, provider, "dcim.cables", "1").await?;
    let endpoint_a = binding_local_id(&state.db_pool, provider, "dcim.interfaces", "2").await?;
    let endpoint_b = binding_local_id(&state.db_pool, provider, "dcim.interfaces", "3").await?;
    for (holder, end) in [(endpoint_a, "A"), (endpoint_b, "B")] {
        let status: String = sqlx::query_scalar("SELECT state FROM sync_inventory_ownership WHERE source_provider_id=$1 AND unit_kind='cable_attachment' AND native_id=$2 AND member_id=$3 AND member_token=$4")
            .bind(provider).bind(holder).bind(cable).bind(end).fetch_one(&state.db_pool).await?;
        assert_eq!(status, "active");
    }

    // Follow-up snapshots intentionally vary presence only after the unchanged
    // capture and its idempotent rerun have passed. Omission is not detachment.
    let mut cables = mock.records("dcim.cables").await;
    cables[0]
        .as_object_mut()
        .ok_or("cable missing")?
        .remove("a_terminations");
    cables[0]
        .as_object_mut()
        .ok_or("cable missing")?
        .remove("b_terminations");
    mock.replace_records("dcim.cables", cables.clone()).await;
    let mut interfaces = mock.records("dcim.interfaces").await;
    for interface in &mut interfaces {
        if [json!(2), json!(3)].contains(&interface["id"]) {
            let fields = interface.as_object_mut().ok_or("interface missing")?;
            fields.remove("cable");
            fields.remove("cable_end");
        }
    }
    mock.replace_records("dcim.interfaces", interfaces).await;
    let (status, body) = post_sync_job(&router, &cookie, provider, &reference).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "completed");
    assert_captured_hardware_rows(&state.db_pool, provider, &manifest).await?;

    // Explicit empty A-side agrees with an explicit forward clear of Interface
    // 2. B remains attached and its omitted reverse side imposes no new claim.
    cables[0]["a_terminations"] = json!([]);
    mock.replace_records("dcim.cables", cables).await;
    let mut interfaces = mock.records("dcim.interfaces").await;
    let endpoint = interfaces
        .iter_mut()
        .find(|row| row["id"] == 2)
        .ok_or("A endpoint missing")?;
    endpoint["cable"] = Value::Null;
    endpoint["cable_end"] = Value::Null;
    mock.replace_records("dcim.interfaces", interfaces).await;
    let (status, body) = post_sync_job(&router, &cookie, provider, &reference).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "completed");
    let (status, body) = post_sync_job(&router, &cookie, provider, &reference).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "completed");
    let old_state: String = sqlx::query_scalar("SELECT state FROM sync_inventory_ownership WHERE source_provider_id=$1 AND unit_kind='cable_attachment' AND native_id=$2 AND member_id=$3 AND member_token='A'")
        .bind(provider).bind(endpoint_a).bind(cable).fetch_one(&state.db_pool).await?;
    assert_eq!(old_state, "active");
    for (external, expected) in [
        ("2", (Some(cable), Some("A".to_string()))),
        ("3", (Some(cable), Some("B".to_string()))),
    ] {
        let id = binding_local_id(&state.db_pool, provider, "dcim.interfaces", external).await?;
        let association: (Option<Uuid>, Option<String>) =
            sqlx::query_as("SELECT cable_id, cable_end FROM dcim_interface WHERE id=$1")
                .bind(id)
                .fetch_one(&state.db_pool)
                .await?;
        assert_eq!(association, expected);
    }
    assert_eq!(
        binding_count(&state.db_pool, provider).await?,
        prerequisite_bindings + 25
    );
    assert_eq!(completed_jobs(&state.db_pool, provider).await?, 5);
    assert_eq!(failed_jobs(&state.db_pool, provider).await?, 1);
    sqlx::query("UPDATE mapping_configurations SET absence_policy='delete_source_owned' WHERE logical_id=$1 AND version_id=$2")
        .bind(reference.logical_id).bind(reference.version_id).execute(&state.db_pool).await?;
    let (status, _) = post_sync_job(&router, &cookie, provider, &reference).await?;
    assert_eq!(status, StatusCode::OK);
    let attachment: Option<Uuid> =
        sqlx::query_scalar("SELECT cable_id FROM dcim_interface WHERE id=$1")
            .bind(endpoint_a)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        attachment,
        Some(cable),
        "one observation must retain the edge"
    );
    let (status, _) = post_sync_job(&router, &cookie, provider, &reference).await?;
    assert_eq!(status, StatusCode::OK);
    let attachment: Option<Uuid> =
        sqlx::query_scalar("SELECT cable_id FROM dcim_interface WHERE id=$1")
            .bind(endpoint_a)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        attachment, None,
        "two observations permit the proved removal"
    );
    sqlx::query("UPDATE dcim_interface SET description='local cable holder drift' WHERE id=$1")
        .bind(endpoint_b)
        .execute(&state.db_pool)
        .await?;
    let mut cables = mock.records("dcim.cables").await;
    cables[0]["b_terminations"] = json!([]);
    mock.replace_records("dcim.cables", cables).await;
    let mut interfaces = mock.records("dcim.interfaces").await;
    let endpoint = interfaces
        .iter_mut()
        .find(|row| row["id"] == 3)
        .ok_or("B endpoint missing")?;
    endpoint["cable"] = Value::Null;
    endpoint["cable_end"] = Value::Null;
    mock.replace_records("dcim.interfaces", interfaces).await;
    let (status, _) = post_sync_job(&router, &cookie, provider, &reference).await?;
    assert!(status.is_success(), "the first absence must remain pending");
    let (status, _) = post_sync_job(&router, &cookie, provider, &reference).await?;
    assert!(
        !status.is_success(),
        "local holder drift must block confirmed removal"
    );
    let retained: (Option<Uuid>, Option<String>) =
        sqlx::query_as("SELECT cable_id,cable_end FROM dcim_interface WHERE id=$1")
            .bind(endpoint_b)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(retained, (Some(cable), Some("B".into())));
    assert!(mock.data_get_count() > 0);
    assert_eq!(mock.write_count(), 0);
    isolated_app::shutdown(harness).await
}

/// Canonical NetBox 4.7 front/rear port-template wire shape, including the
/// embedded relationship. It deliberately has no
/// `/api/dcim/port-template-mappings/` collection: the catalogue key is
/// projected from `dcim.front-port-templates` `rear_ports`.
const PORT_TEMPLATE_WIRE: &str = include_str!("fixtures/netbox/port_template_wire.json");

/// Advertise the whole approved catalogue with its real REST collection, except
/// the ORM-only `dcim.port-template-mappings` key, which has none.
fn port_template_wire_manifest(state: &AppState, suffix: &str) -> Result<Value, TestError> {
    let mut manifest = synthetic_manifest(suffix)?;
    let wire: Value = serde_json::from_str(PORT_TEMPLATE_WIRE)?;
    let resources = manifest["resources"]
        .as_object_mut()
        .ok_or("resources missing")?;
    for (key, entry) in wire["resources"]
        .as_object()
        .ok_or("wire resources missing")?
    {
        resources.insert(key.clone(), entry.clone());
    }
    for resource in LocalInventoryCatalog::new(state.db_pool.clone()).resources() {
        let key = resource.source_entity.as_str().to_string();
        if resources.contains_key(&key) {
            continue;
        }
        let entry = if key == InventoryEntity::PortTemplateMapping.source_key() {
            json!({ "records": [] })
        } else {
            json!({
                "api_path": format!("/api/{}/", key.replace('.', "/")),
                "records": []
            })
        };
        resources.insert(key, entry);
    }
    assert!(
        resources[InventoryEntity::PortTemplateMapping.source_key()]
            .get("api_path")
            .is_none(),
        "the derived catalogue key must not advertise a REST collection"
    );
    Ok(manifest)
}

/// The real-wire proof for the derived mapping resource: the registry has no
/// `port-template-mappings` collection, the relationship exists only as embedded
/// `rear_ports`, and every position becomes one typed mapping row.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn embedded_front_rear_template_relationships_import_as_mapping_rows() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = port_template_wire_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    assert!(
        mock.schema()["paths"]
            .get("/api/dcim/port-template-mappings/")
            .is_none(),
        "the synthetic registry must mirror the real 4.7 surface"
    );
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;

    let job = run_pull_direct(&state, &mock, provider, &reference).await?;
    let extracted = job.stats["extracted"].as_u64().ok_or("extracted count")?;
    assert_eq!(
        job.stats["committed"].as_u64().ok_or("committed count")? + 3,
        extracted,
        "every projected mapping row commits with the ordinary rows"
    );
    assert_eq!(
        job.stats["entities_extracted"]["dcim.port-template-mappings"],
        2
    );

    let pool = &state.db_pool;
    let front = binding_local_id(pool, provider, "dcim.front-port-templates", "1").await?;
    let rear = binding_local_id(pool, provider, "dcim.rear-port-templates", "1").await?;
    let device_type = binding_local_id(pool, provider, "dcim.device-types", "1").await?;
    let mut mapping_provenance = Vec::new();
    for (position, rear_position) in [(1i16, 2i16), (2, 1)] {
        let mapping = binding_local_id(
            pool,
            provider,
            "dcim.port-template-mappings",
            &format!("dcim.front-port-templates/1/position/{position}"),
        )
        .await?;
        let proof: (String, Uuid) = sqlx::query_as("SELECT state, created_job_id FROM sync_inventory_ownership WHERE source_provider_id=$1 AND unit_kind='record' AND native_table='dcim_porttemplatemapping' AND native_id=$2")
            .bind(provider).bind(mapping).fetch_one(pool).await?;
        assert_eq!(proof.0, "active");
        mapping_provenance.push((mapping, proof.1));
        let row: (Uuid, Uuid, i16, i16, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
            "SELECT front_port_id, rear_port_id, front_port_position, \
             rear_port_position, device_type_id, module_type_id \
             FROM dcim_porttemplatemapping WHERE id=$1",
        )
        .bind(mapping)
        .fetch_one(pool)
        .await?;
        assert_eq!(
            row,
            (
                front,
                rear,
                position,
                rear_position,
                Some(device_type),
                None
            ),
            "the derived row keeps both positions and the parent scope"
        );
    }

    // One page serves both the template rows and the projected relationship.
    assert_eq!(
        mock.requested("/api/dcim/front-port-templates/").await,
        1,
        "the parent page is fetched once and shared with the projection"
    );
    let requested = mock.requested_paths().await;
    assert!(
        !requested
            .iter()
            .any(|path| path.contains("port-template-mappings")),
        "no request may address a collection that does not exist"
    );
    assert_eq!(mock.write_count(), 0);

    // A repeat pull reuses the same identities and never duplicates a row.
    let bindings = binding_count(pool, provider).await?;
    let again = run_pull_direct(&state, &mock, provider, &reference).await?;
    assert_eq!(
        again.stats["entities_extracted"]["dcim.port-template-mappings"],
        2
    );
    assert_eq!(binding_count(pool, provider).await?, bindings);
    assert_eq!(
        binding_local_id(pool, provider, "dcim.front-port-templates", "1").await?,
        front
    );

    let mut fronts = mock.records("dcim.front-port-templates").await;
    fronts[0]["rear_ports"][0]["rear_port_position"] = json!(1);
    fronts[0]["rear_ports"][1]["rear_port_position"] = json!(2);
    mock.replace_records("dcim.front-port-templates", fronts)
        .await;
    let mut rears = mock.records("dcim.rear-port-templates").await;
    rears[0]["front_ports"][0]["position"] = json!(1);
    rears[0]["front_ports"][1]["position"] = json!(2);
    mock.replace_records("dcim.rear-port-templates", rears)
        .await;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    for (position, (id, created_job)) in mapping_provenance.iter().enumerate() {
        let (actual, status, original): (i16, String, Uuid) = sqlx::query_as("SELECT m.rear_port_position, o.state, o.created_job_id FROM dcim_porttemplatemapping m JOIN sync_inventory_ownership o ON o.native_table='dcim_porttemplatemapping' AND o.native_id=m.id AND o.unit_kind='record' WHERE m.id=$1")
            .bind(id).fetch_one(pool).await?;
        assert_eq!(actual, (position + 1) as i16);
        assert_eq!(status, "active");
        assert_eq!(&original, created_job);
    }

    let changed = mapping_provenance[0].0;
    let mut tx = pool.begin().await?;
    let saved: Value =
        sqlx::query_scalar("SELECT to_jsonb(m) FROM dcim_porttemplatemapping m WHERE id=$1")
            .bind(changed)
            .fetch_one(&mut *tx)
            .await?;
    sqlx::query("DELETE FROM dcim_porttemplatemapping WHERE id=$1")
        .bind(changed)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO dcim_porttemplatemapping SELECT (jsonb_populate_record(NULL::dcim_porttemplatemapping,$1)).*")
        .bind(saved).execute(&mut *tx).await?;
    tx.commit().await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    let retired: String = sqlx::query_scalar("SELECT state FROM sync_inventory_ownership WHERE native_table='dcim_porttemplatemapping' AND native_id=$1 AND unit_kind='record'")
        .bind(changed).fetch_one(pool).await?;
    assert_eq!(retired, "relinquished");
    let original = mapping_provenance[1].0;
    let adopted = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    let saved: Value = sqlx::query_scalar("SELECT to_jsonb(m) || jsonb_build_object('id',$2::uuid) FROM dcim_porttemplatemapping m WHERE id=$1")
        .bind(original).bind(adopted).fetch_one(&mut *tx).await?;
    sqlx::query("DELETE FROM dcim_porttemplatemapping WHERE id=$1")
        .bind(original)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO dcim_porttemplatemapping SELECT (jsonb_populate_record(NULL::dcim_porttemplatemapping,$1)).*")
        .bind(saved).execute(&mut *tx).await?;
    sqlx::query("UPDATE sync_inventory_binding SET local_id=$3 WHERE domain_id=$1 AND source_entity='dcim.port-template-mappings' AND local_id=$2")
        .bind(provider).bind(original).bind(adopted).execute(&mut *tx).await?;
    tx.commit().await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    let adopted_proof: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sync_inventory_ownership WHERE unit_kind='record' AND native_table='dcim_porttemplatemapping' AND native_id=$1)")
        .bind(adopted).fetch_one(pool).await?;
    assert!(
        !adopted_proof,
        "a rebound pre-existing mapping is not source-created"
    );
    mapping_provenance[1].0 = adopted;

    // Clearing the embedded relationship upstream projects no mapping record.
    // Live pulls upsert the records a snapshot contains; bound rows for absent
    // records are retained, exactly as the sealed transfer path's
    // `retain_absence: retain_and_report` policy states. Withdrawing them is a
    // product decision, not a silent delete in a source adapter.
    let mut fronts = mock.records("dcim.front-port-templates").await;
    fronts[0]["rear_ports"] = json!([]);
    mock.replace_records("dcim.front-port-templates", fronts)
        .await;
    let mut rears = mock.records("dcim.rear-port-templates").await;
    rears[0]["front_ports"] = json!([]);
    mock.replace_records("dcim.rear-port-templates", rears)
        .await;
    let cleared = run_pull_direct(&state, &mock, provider, &reference).await?;
    assert_eq!(
        cleared.stats["entities_extracted"]
            .get("dcim.port-template-mappings")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        0,
        "an emptied relationship projects no mapping record"
    );
    assert_eq!(
        binding_local_id(pool, provider, "dcim.front-port-templates", "1").await?,
        front,
        "unrelated rows keep their identity"
    );
    for (id, _) in &mapping_provenance {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM dcim_porttemplatemapping WHERE id=$1)",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        assert!(exists, "absence must not delete a mapping");
    }
    assert_eq!(mock.write_count(), 0, "the whole sequence is read-only");
    Ok(())
}

/// The mandated ordinary path: authenticated `POST /api/v1/sync/jobs` against a
/// real HTTP source, asserting the native rows, the external bindings, the
/// generic-FK/primary-IP cycle, the tag catalogue and custom-field values, and
/// that the pull issued reads only.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn authenticated_pull_imports_full_graph_read_only() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = generation_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;

    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;

    // Provider creation with `bootstrap: false` must not write to the source.
    let provider_id = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    assert_eq!(
        mock.write_count(),
        0,
        "creating a provider with bootstrap=false must not write to the source"
    );
    assert_eq!(
        mock.schema_get_count(),
        0,
        "creating a provider must not even read the source schema"
    );

    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;

    let (status, body) = tokio::time::timeout(
        Duration::from_secs(60),
        post_sync_job(&router, &cookie, provider_id, &reference),
    )
    .await
    .map_err(|_| "sync job did not finish within 60s")??;
    assert_eq!(
        status,
        StatusCode::OK,
        "sync job failed: {}",
        serde_json::to_string(&body).unwrap_or_default()
    );
    assert_eq!(body["status"].as_str(), Some("completed"));
    let expected_version = reference.to_wire();
    assert_eq!(
        body["mapping_version"].as_str(),
        Some(expected_version.as_str())
    );

    // Read-only towards the provider: GETs only, no write verb at all.
    assert!(
        mock.data_get_count() > 0,
        "the pull must read every enabled resource over HTTP"
    );
    assert_eq!(
        mock.write_count(),
        0,
        "the pull must never POST/PATCH/DELETE the source"
    );

    let stats = &body["stats"];
    assert!(
        stats["extracted"].as_u64().unwrap_or(0) > 0,
        "stats must record extracted records"
    );
    assert_eq!(stats["tag_memberships_committed"], 3);
    assert_eq!(
        stats["committed"].as_u64().ok_or("row count missing")? + 3,
        stats["extracted"]
            .as_u64()
            .ok_or("extraction count missing")?
    );

    let pool = &state.db_pool;
    let site_id = binding_local_id(pool, provider_id, "dcim.sites", "1").await?;
    let device_id = binding_local_id(pool, provider_id, "dcim.devices", "1").await?;
    let interface_id = binding_local_id(pool, provider_id, "dcim.interfaces", "1").await?;
    let ip_id = binding_local_id(pool, provider_id, "ipam.ip-addresses", "1").await?;
    let mac_id = binding_local_id(pool, provider_id, "dcim.mac-addresses", "1").await?;
    let vm_id = binding_local_id(pool, provider_id, "virtualization.virtual-machines", "1").await?;
    let service_id = binding_local_id(pool, provider_id, "ipam.services", "1").await?;
    let role_id = binding_local_id(pool, provider_id, "dcim.device-roles", "1").await?;
    let device_type_id = binding_local_id(pool, provider_id, "dcim.device-types", "1").await?;

    let vm_name: String =
        sqlx::query_scalar("SELECT name FROM virtualization_virtualmachine WHERE id = $1")
            .bind(vm_id)
            .fetch_one(pool)
            .await?;
    assert_eq!(vm_name, format!("syn-vm-1-{}", mock.suffix));

    let (site_name, site_slug, site_tags): (String, String, Vec<String>) =
        sqlx::query_as("SELECT name, slug, tags FROM dcim_site WHERE id = $1")
            .bind(site_id)
            .fetch_one(pool)
            .await?;
    assert_eq!(site_name, format!("Synthetic Site-{}", mock.suffix));
    assert_eq!(site_slug, format!("synthetic-site-{}", mock.suffix));
    let tag_id = binding_local_id(pool, provider_id, "extras.tags", "1").await?;
    assert_eq!(
        site_tags,
        vec![tag_id.to_string()],
        "membership uses the bound catalog UUID"
    );

    let (device_role, device_site, device_type, primary_ip4): (Uuid, Uuid, Uuid, Uuid) =
        sqlx::query_as(
            "SELECT role_id, site_id, device_type_id, primary_ip4_id FROM dcim_device WHERE id = $1",
        )
        .bind(device_id)
        .fetch_one(pool)
        .await?;
    assert_eq!(device_role, role_id);
    assert_eq!(device_site, site_id);
    assert_eq!(device_type, device_type_id);
    assert_eq!(
        primary_ip4, ip_id,
        "the primary-IP foreign key resolves to the local ip-address id"
    );

    let device_custom: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_device WHERE id = $1")
            .bind(device_id)
            .fetch_one(pool)
            .await?;
    assert_eq!(
        device_custom[format!("owner_team_{}", mock.suffix.replace('-', "_"))].as_str(),
        Some("ops"),
        "source custom-field values are preserved on the row"
    );

    let interface_device: Uuid =
        sqlx::query_scalar("SELECT device_id FROM dcim_interface WHERE id = $1")
            .bind(interface_id)
            .fetch_one(pool)
            .await?;
    assert_eq!(interface_device, device_id);

    // Primary-IP cycle: ip -> interface (GFK) -> device; the GFK id column holds
    // the local UUID, and the type column the seeded content type, never the
    // remote integer or the raw `app.model` token.
    let interface_content_type = content_type_id(pool, "dcim", "interface").await?;
    let (assigned_object, assigned_object_type): (Uuid, Uuid) = sqlx::query_as(
        "SELECT assigned_object_id, assigned_object_type_id FROM ipam_ipaddress WHERE id = $1",
    )
    .bind(ip_id)
    .fetch_one(pool)
    .await?;
    assert_eq!(assigned_object, interface_id);
    assert_eq!(assigned_object_type, interface_content_type);

    let mac_object: Uuid =
        sqlx::query_scalar("SELECT assigned_object_id FROM dcim_macaddress WHERE id = $1")
            .bind(mac_id)
            .fetch_one(pool)
            .await?;
    assert_eq!(mac_object, interface_id);

    let (service_parent, service_parent_type, port_mappings): (Uuid, Uuid, Vec<String>) =
        sqlx::query_as(
            "SELECT parent_object_id, parent_object_type_id, port_mappings FROM ipam_service WHERE id = $1",
        )
        .bind(service_id)
        .fetch_one(pool)
        .await?;
    let device_content_type = content_type_id(pool, "dcim", "device").await?;
    assert_eq!(service_parent, device_id);
    assert_eq!(service_parent_type, device_content_type);
    assert_eq!(port_mappings, vec!["tcp/443", "tcp/80"]);

    let (tag_name, tag_slug, tag_color, tag_weight): (String, String, String, i32) =
        sqlx::query_as("SELECT name, slug, color, weight FROM inventory_tag WHERE slug = $1")
            .bind(format!("edge-{}", mock.suffix))
            .fetch_one(pool)
            .await?;
    assert_eq!(tag_name, format!("edge-{}", mock.suffix));
    assert_eq!(tag_slug, format!("edge-{}", mock.suffix));
    assert_eq!(tag_color, "00ff00");
    assert_eq!(tag_weight, 100);

    // PIP-474: a caller allowed to execute a run but denied the source's own
    // read still gets the committed identity and status of that run. The
    // refusal branch publishes a canonical allowlist — no typed evidence and no
    // raw statistics — while the unrestricted reader keeps both.
    assert!(
        body.get("coverage").is_some(),
        "the unrestricted reader keeps the typed run evidence: {body}"
    );

    let (restricted, restricted_name) =
        seed_restricted_user(&state.db_pool, "pip474-deny-post").await?;
    let domain: Uuid = sqlx::query_scalar("SELECT domain_id FROM sync_provider WHERE id = $1")
        .bind(provider_id)
        .fetch_one(&state.db_pool)
        .await?;
    let bound_targets: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT local_id FROM sync_inventory_binding WHERE domain_id = $1",
    )
    .bind(domain)
    .fetch_all(&state.db_pool)
    .await?;
    assert!(bound_targets.contains(&site_id));
    let policy_suffix = unique_suffix();
    create_policy(
        &router,
        &cookie,
        json!({
            "name": format!("pip474 execute {policy_suffix}"),
            "effect": "allow",
            "actions": ["EXECUTE"],
            "resource_types": ["inventory"],
            "resources": ["*"],
            "subjects": [format!("user:{restricted}")],
            "enabled": true
        }),
    )
    .await?;
    create_policy(
        &router,
        &cookie,
        json!({
            "name": format!("pip474 update bound rows {policy_suffix}"),
            "effect": "allow",
            "actions": ["UPDATE"],
            "resource_types": ["inventory"],
            "resources": bound_targets.iter().map(|id| format!("inventory:{id}")).collect::<Vec<_>>(),
            "subjects": [format!("user:{restricted}")],
            "enabled": true
        }),
    )
    .await?;
    create_policy(
        &router,
        &cookie,
        json!({
            "name": format!("pip474 read {policy_suffix}"),
            "effect": "allow",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "resources": ["*"],
            "subjects": [format!("user:{restricted}")],
            "enabled": true
        }),
    )
    .await?;
    create_policy(
        &router,
        &cookie,
        json!({
            "name": format!("pip474 denied source {policy_suffix}"),
            "effect": "deny",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "resources": [format!("inventory:source:{provider_id}")],
            "constraints": {"sync_domain_id": domain.to_string()},
            "subjects": [format!("user:{restricted}")],
            "enabled": true
        }),
    )
    .await?;
    let restricted_cookie = login_and_get_cookie(&router, &restricted_name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("restricted login failed")?;

    let description = format!("description from an authorized update {policy_suffix}");
    let mut sites = mock.records("dcim.sites").await;
    sites[0]["description"] = json!(description);
    mock.replace_records("dcim.sites", sites).await;
    let (status, restricted_body) = tokio::time::timeout(
        Duration::from_secs(60),
        post_sync_job(&router, &restricted_cookie, provider_id, &reference),
    )
    .await
    .map_err(|_| "denied sync job did not finish within 60s")??;
    assert_eq!(
        status,
        StatusCode::OK,
        "the executed run must still answer: {}",
        serde_json::to_string(&restricted_body).unwrap_or_default()
    );
    let restricted_job = restricted_body["id"]
        .as_str()
        .ok_or("committed job id")?
        .to_string();
    Uuid::parse_str(&restricted_job)?;
    assert_eq!(restricted_body["status"].as_str(), Some("completed"));
    assert!(
        restricted_body["stats"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty),
        "a denied source read receives no run statistics: {restricted_body}"
    );
    let rendered = restricted_body.to_string();
    for hidden in [
        "coverage",
        "census",
        "origin",
        "source_capability",
        "reconciliation",
        "entities_extracted",
        "entities_committed",
        "traversed",
        "withheld",
        "counts",
    ] {
        assert!(
            !rendered.contains(&format!("\"{hidden}\"")),
            "a denied source read must not disclose {hidden}: {restricted_body}"
        );
    }
    let committed: String = sqlx::query_scalar("SELECT status FROM sync_job WHERE id = $1")
        .bind(Uuid::parse_str(&restricted_job)?)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(committed, "completed", "the run itself committed");
    let stored_description: String =
        sqlx::query_scalar("SELECT description FROM dcim_site WHERE id = $1")
            .bind(site_id)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(stored_description, description);

    let (denied_detail, _) = request(
        &router,
        "GET",
        &format!("/api/v1/sync/jobs/{restricted_job}"),
        None,
        Some(&restricted_cookie),
    )
    .await?;
    assert_eq!(
        denied_detail,
        StatusCode::FORBIDDEN,
        "the same actor is denied the addressed run read"
    );

    let (admin_status, admin_bytes) = request(
        &router,
        "GET",
        &format!("/api/v1/sync/jobs/{restricted_job}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(admin_status, StatusCode::OK);
    let admin_body: Value = serde_json::from_slice(&admin_bytes)?;
    assert!(
        admin_body.get("coverage").is_some(),
        "the unrestricted reader keeps the typed evidence of the same run: {admin_body}"
    );

    Ok(())
}

/// Re-running the same immutable reference keeps the scoped identity, and a
/// renamed source row updates the same local UUID in place.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn repeat_pull_is_idempotent_and_updates_the_same_row() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let mock = spawn_mock_netbox().await?;
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let provider_id = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;

    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let first_bindings = binding_count(&state.db_pool, provider_id).await?;
    let site_id = binding_local_id(&state.db_pool, provider_id, "dcim.sites", "1").await?;
    let device_id = binding_local_id(&state.db_pool, provider_id, "dcim.devices", "1").await?;

    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    assert_eq!(
        binding_count(&state.db_pool, provider_id).await?,
        first_bindings,
        "a repeat pull must not add or duplicate bindings"
    );
    assert_eq!(
        binding_local_id(&state.db_pool, provider_id, "dcim.sites", "1").await?,
        site_id,
        "the scoped identity is stable across runs"
    );

    // Rename the source row: same external id, new natural key. The binding,
    // not the name, is the identity, so the local UUID is reused.
    let mut sites = mock.records("dcim.sites").await;
    let renamed = format!("Renamed Site-{}", mock.suffix);
    let renamed_slug = format!("renamed-site-{}", mock.suffix);
    sites[0]["name"] = Value::String(renamed.clone());
    sites[0]["slug"] = Value::String(renamed_slug.clone());
    mock.replace_records("dcim.sites", sites).await;

    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    assert_eq!(
        binding_local_id(&state.db_pool, provider_id, "dcim.sites", "1").await?,
        site_id,
        "renaming a source row must not re-key the binding"
    );
    let (name, slug): (String, String) =
        sqlx::query_as("SELECT name, slug FROM dcim_site WHERE id = $1")
            .bind(site_id)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(name, renamed);
    assert_eq!(slug, renamed_slug);
    let device_site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id = $1")
        .bind(device_id)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(
        device_site, site_id,
        "references to the renamed row resolve to the same local UUID"
    );

    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn source_timestamps_round_trip_without_overwriting_local_dates() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let mock = spawn_mock_netbox().await?;
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let provider_id = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;

    let mut sites = mock.records("dcim.sites").await;
    let fields = sites[0].as_object_mut().ok_or("site object missing")?;
    fields.remove("created");
    fields.remove("last_updated");
    mock.replace_records("dcim.sites", sites).await;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    assert_eq!(
        site_source_dates(&state.db_pool, provider_id).await?,
        (None, None)
    );
    let site_id = binding_local_id(&state.db_pool, provider_id, "dcim.sites", "1").await?;
    let local_synced: Option<DateTime<Utc>> =
        Some(serde_json::from_value(json!("2025-01-01T00:00:00Z"))?);
    sqlx::query("UPDATE dcim_site SET piping_synced_at = $2 WHERE id = $1")
        .bind(site_id)
        .bind(local_synced)
        .execute(&state.db_pool)
        .await?;

    let mut sites = mock.records("dcim.sites").await;
    sites[0]["created"] = json!("2020-02-29T01:02:03.123456000000000+03:00");
    sites[0]["last_updated"] = json!("2020-03-01T00:00:00Z");
    mock.replace_records("dcim.sites", sites).await;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let mut expected: (Option<DateTime<Utc>>, Option<DateTime<Utc>>) = (
        Some(serde_json::from_value(json!(
            "2020-02-28T22:02:03.123456Z"
        ))?),
        Some(serde_json::from_value(json!("2020-03-01T00:00:00Z"))?),
    );
    assert_eq!(
        site_source_dates(&state.db_pool, provider_id).await?,
        expected
    );
    let retained_synced: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT piping_synced_at FROM dcim_site WHERE id = $1")
            .bind(site_id)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(retained_synced, local_synced);
    assert_ne!(retained_synced, expected.0);
    assert_ne!(retained_synced, expected.1);

    let mut sites = mock.records("dcim.sites").await;
    let fields = sites[0].as_object_mut().ok_or("site object missing")?;
    fields.remove("created");
    fields.remove("last_updated");
    mock.replace_records("dcim.sites", sites).await;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    assert_eq!(
        site_source_dates(&state.db_pool, provider_id).await?,
        expected
    );

    let mut sites = mock.records("dcim.sites").await;
    sites[0]["last_updated"] = json!("2020-04-01T00:00:00Z");
    mock.replace_records("dcim.sites", sites).await;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    expected.1 = Some(serde_json::from_value(json!("2020-04-01T00:00:00Z"))?);
    assert_eq!(
        site_source_dates(&state.db_pool, provider_id).await?,
        expected
    );

    let mut sites = mock.records("dcim.sites").await;
    sites[0]["created"] = Value::Null;
    sites[0]
        .as_object_mut()
        .ok_or("site object missing")?
        .remove("last_updated");
    mock.replace_records("dcim.sites", sites).await;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let cleared = (None, expected.1);
    assert_eq!(
        site_source_dates(&state.db_pool, provider_id).await?,
        cleared
    );

    let original_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id = $1")
        .bind(site_id)
        .fetch_one(&state.db_pool)
        .await?;
    let original_binding_count = binding_count(&state.db_pool, provider_id).await?;
    let mut sites = mock.records("dcim.sites").await;
    sites[0]["name"] = json!(format!("must-not-commit-{}", mock.suffix));
    sites[0]["last_updated"] = json!("invalid-source-date");
    mock.replace_records("dcim.sites", sites).await;
    assert!(
        run_pull_direct(&state, &mock, provider_id, &reference)
            .await
            .is_err()
    );
    assert_eq!(
        site_source_dates(&state.db_pool, provider_id).await?,
        cleared
    );
    assert_eq!(
        binding_count(&state.db_pool, provider_id).await?,
        original_binding_count
    );
    let retained_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id = $1")
        .bind(site_id)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(retained_name, original_name);
    let retained_synced: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT piping_synced_at FROM dcim_site WHERE id = $1")
            .bind(site_id)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(retained_synced, local_synced);
    assert_eq!(
        binding_local_id(&state.db_pool, provider_id, "dcim.sites", "1").await?,
        site_id
    );
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn bound_custom_field_keeps_an_arbitrary_local_uuid_on_rerun() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = port_template_wire_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider_id = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let source = mock.records("extras.custom-fields").await;
    let external_id = source[0]["id"].to_string();
    let original_id = binding_local_id(
        &state.db_pool,
        provider_id,
        "extras.custom-fields",
        &external_id,
    )
    .await?;
    let arbitrary_id = Uuid::now_v7();
    let mut transaction = state.db_pool.begin().await?;
    let name: String = sqlx::query_scalar("SELECT name FROM custom_field WHERE id=$1")
        .bind(original_id)
        .fetch_one(&mut *transaction)
        .await?;
    // Seed an existing source-owned definition whose UUID was not generated by
    // this importer. All metadata and scope relations stay intact.
    sqlx::query("UPDATE custom_field SET name=$2 WHERE id=$1")
        .bind(original_id)
        .bind(format!("retired_{}", original_id.simple()))
        .execute(&mut *transaction)
        .await?;
    sqlx::query("INSERT INTO custom_field SELECT (jsonb_populate_record(NULL::custom_field, to_jsonb(original) || jsonb_build_object('id',$2::uuid,'name',$3::text))).* FROM custom_field original WHERE id=$1")
        .bind(original_id).bind(arbitrary_id).bind(&name).execute(&mut *transaction).await?;
    sqlx::query("UPDATE custom_field_object_type SET custom_field_id=$2 WHERE custom_field_id=$1")
        .bind(original_id)
        .bind(arbitrary_id)
        .execute(&mut *transaction)
        .await?;
    sqlx::query("DELETE FROM custom_field WHERE id=$1")
        .bind(original_id)
        .execute(&mut *transaction)
        .await?;
    let rebound = sqlx::query("UPDATE sync_inventory_binding SET local_id=$4 WHERE domain_id=$1 AND source_entity='extras.custom-fields' AND external_id=$2 AND local_id=$3")
        .bind(provider_id).bind(&external_id).bind(original_id).bind(arbitrary_id)
        .execute(&mut *transaction).await?;
    assert_eq!(rebound.rows_affected(), 1);
    transaction.commit().await?;

    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    assert_eq!(
        binding_local_id(
            &state.db_pool,
            provider_id,
            "extras.custom-fields",
            &external_id,
        )
        .await?,
        arbitrary_id,
        "the persisted custom-field binding wins over a newly derived UUID"
    );
    let retained: Uuid = sqlx::query_scalar("SELECT id FROM custom_field WHERE name=$1")
        .bind(name)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(retained, arbitrary_id);
    let restored_original: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM custom_field WHERE id=$1)")
            .bind(original_id)
            .fetch_one(&state.db_pool)
            .await?;
    assert!(!restored_original);
    let adopted_proof: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sync_inventory_ownership WHERE native_table='custom_field' AND native_id=$1)")
        .bind(arbitrary_id).fetch_one(&state.db_pool).await?;
    assert!(!adopted_proof, "an old binding must not create provenance");
    Ok(())
}

#[cfg(private_site_proof_migration)]
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn site_proof_survives_schema_upgrade_and_ordinary_pull() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = port_template_wire_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider_id = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let site = binding_local_id(&state.db_pool, provider_id, "dcim.sites", "1").await?;
    let canonical: String = sqlx::query_scalar("SELECT last_applied_digest FROM sync_inventory_ownership WHERE source_provider_id=$1 AND native_id=$2 AND unit_kind='record' AND state='active'")
        .bind(provider_id).bind(site).fetch_one(&state.db_pool).await?;
    // Reconstruct the digest stored before 0032, retaining the complete
    // catalogue junction and lifecycle history for this Site.
    let old: String = sqlx::query_scalar("WITH parts AS (SELECT 1 n, (to_jsonb(s)-'site_type_id')::text value FROM dcim_site s WHERE id=$1 UNION ALL SELECT 2, 'dcim_site_asns' UNION ALL SELECT 3, COALESCE(jsonb_agg(to_jsonb(m) ORDER BY to_jsonb(m)::text),'[]'::jsonb)::text FROM dcim_site_asns m WHERE site_id=$1 UNION ALL SELECT 4, COALESCE(jsonb_agg(jsonb_build_array(native_unit_key,generation) ORDER BY native_unit_key),'[]'::jsonb)::text FROM sync_native_unit_lifecycle WHERE native_table='dcim_site_asns' AND split_part(native_unit_key,'/',2)=$1::text) SELECT encode(digest(string_agg(int8send(octet_length(convert_to(value,'UTF8'))::bigint)||convert_to(value,'UTF8'),''::bytea ORDER BY n),'sha256'),'hex') FROM parts")
        .bind(site).fetch_one(&state.db_pool).await?;
    assert_ne!(old, canonical);
    sqlx::query("UPDATE sync_inventory_ownership SET last_applied_digest=$3 WHERE source_provider_id=$1 AND native_id=$2 AND unit_kind='record' AND state='active'")
        .bind(provider_id).bind(site).bind(old).execute(&state.db_pool).await?;
    sqlx::raw_sql(include_str!("../migrations/0035_site_ownership_proof.sql"))
        .execute(&state.db_pool)
        .await?;
    let translated: String = sqlx::query_scalar("SELECT last_applied_digest FROM sync_inventory_ownership WHERE source_provider_id=$1 AND native_id=$2 AND unit_kind='record' AND state='active'")
        .bind(provider_id).bind(site).fetch_one(&state.db_pool).await?;
    assert_eq!(translated, canonical);
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let status: String = sqlx::query_scalar("SELECT state FROM sync_inventory_ownership WHERE source_provider_id=$1 AND native_id=$2 AND unit_kind='record'")
        .bind(provider_id).bind(site).fetch_one(&state.db_pool).await?;
    assert_eq!(status, "active");
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn source_record_provenance_survives_noop_but_not_local_drift() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = port_template_wire_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider_id = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let custom = mock.records("extras.custom-fields").await;
    let custom_external = custom[0]["id"].to_string();
    let device = binding_local_id(&state.db_pool, provider_id, "dcim.devices", "1").await?;
    let interface = binding_local_id(&state.db_pool, provider_id, "dcim.interfaces", "1").await?;
    let site = binding_local_id(&state.db_pool, provider_id, "dcim.sites", "1").await?;
    let vm = binding_local_id(
        &state.db_pool,
        provider_id,
        "virtualization.virtual-machines",
        "1",
    )
    .await?;
    let ip = binding_local_id(&state.db_pool, provider_id, "ipam.ip-addresses", "1").await?;
    let field = binding_local_id(
        &state.db_pool,
        provider_id,
        "extras.custom-fields",
        &custom_external,
    )
    .await?;
    for id in [device, interface, field, site, vm, ip] {
        let ownership: (String, String) = sqlx::query_as("SELECT state, unit_kind FROM sync_inventory_ownership WHERE source_provider_id=$1 AND native_id=$2 AND unit_kind='record'")
            .bind(provider_id).bind(id).fetch_one(&state.db_pool).await?;
        assert_eq!(ownership, ("active".into(), "record".into()));
    }
    let initial: String = sqlx::query_scalar("SELECT last_applied_digest FROM sync_inventory_ownership WHERE source_provider_id=$1 AND native_id=$2 AND unit_kind='record' AND state='active'")
        .bind(provider_id).bind(field).fetch_one(&state.db_pool).await?;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let repeated: String = sqlx::query_scalar("SELECT last_applied_digest FROM sync_inventory_ownership WHERE source_provider_id=$1 AND native_id=$2 AND unit_kind='record' AND state='active'")
        .bind(provider_id).bind(field).fetch_one(&state.db_pool).await?;
    assert_eq!(initial, repeated);
    sqlx::query("UPDATE custom_field SET description='local drift' WHERE id=$1")
        .bind(field)
        .execute(&state.db_pool)
        .await?;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let status: String = sqlx::query_scalar(
        "SELECT state FROM sync_inventory_ownership WHERE source_provider_id=$1 AND native_id=$2 AND unit_kind='record'",
    )
    .bind(provider_id)
    .bind(field)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(status, "relinquished");
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn source_record_recreated_locally_cannot_regain_provenance() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = port_template_wire_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    let source = mock.records("extras.custom-fields").await;
    let field = binding_local_id(
        &state.db_pool,
        provider,
        "extras.custom-fields",
        &source[0]["id"].to_string(),
    )
    .await?;
    let mut tx = state.db_pool.begin().await?;
    let row: Value = sqlx::query_scalar("SELECT to_jsonb(f) FROM custom_field f WHERE id=$1")
        .bind(field)
        .fetch_one(&mut *tx)
        .await?;
    let scopes: Vec<Uuid> = sqlx::query_scalar(
        "SELECT content_type_id FROM custom_field_object_type WHERE custom_field_id=$1",
    )
    .bind(field)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM custom_field WHERE id=$1")
        .bind(field)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO custom_field SELECT (jsonb_populate_record(NULL::custom_field,$1)).*")
        .bind(row)
        .execute(&mut *tx)
        .await?;
    for scope in scopes {
        sqlx::query(
            "INSERT INTO custom_field_object_type(custom_field_id,content_type_id) VALUES ($1,$2)",
        )
        .bind(field)
        .bind(scope)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    let status: String = sqlx::query_scalar(
        "SELECT state FROM sync_inventory_ownership WHERE source_provider_id=$1 AND native_id=$2 AND unit_kind='record'",
    )
    .bind(provider)
    .bind(field)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(status, "relinquished");
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn source_junction_proof_preserves_local_members_and_relinquishes_recreated_edge()
-> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = port_template_wire_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    let source = mock.records("extras.custom-fields").await;
    let field = binding_local_id(
        &state.db_pool,
        provider,
        "extras.custom-fields",
        &source[0]["id"].to_string(),
    )
    .await?;
    let member: Uuid = sqlx::query_scalar("SELECT content_type_id FROM custom_field_object_type WHERE custom_field_id=$1 ORDER BY content_type_id LIMIT 1")
        .bind(field).fetch_one(&state.db_pool).await?;
    let read_state = || {
        sqlx::query_scalar::<_, String>("SELECT state FROM sync_inventory_ownership WHERE source_provider_id=$1 AND unit_kind='junction_member' AND native_table='custom_field_object_type' AND native_id=$2 AND member_id=$3")
        .bind(provider).bind(field).bind(member).fetch_one(&state.db_pool)
    };
    assert_eq!(read_state().await?, "active");
    run_pull_direct(&state, &mock, provider, &reference).await?;
    assert_eq!(read_state().await?, "active");
    let local: Uuid = sqlx::query_scalar("SELECT id FROM inventory_content_type WHERE id NOT IN (SELECT content_type_id FROM custom_field_object_type WHERE custom_field_id=$1) ORDER BY id LIMIT 1")
        .bind(field).fetch_one(&state.db_pool).await?;
    sqlx::query(
        "INSERT INTO custom_field_object_type(custom_field_id,content_type_id) VALUES ($1,$2)",
    )
    .bind(field)
    .bind(local)
    .execute(&state.db_pool)
    .await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    let local_present: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM custom_field_object_type WHERE custom_field_id=$1 AND content_type_id=$2)")
        .bind(field).bind(local).fetch_one(&state.db_pool).await?;
    let local_claimed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sync_inventory_ownership WHERE unit_kind='junction_member' AND native_table='custom_field_object_type' AND native_id=$1 AND member_id=$2)")
        .bind(field).bind(local).fetch_one(&state.db_pool).await?;
    assert!(local_present);
    assert!(!local_claimed);
    let mut tx = state.db_pool.begin().await?;
    sqlx::query(
        "DELETE FROM custom_field_object_type WHERE custom_field_id=$1 AND content_type_id=$2",
    )
    .bind(field)
    .bind(member)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO custom_field_object_type(custom_field_id,content_type_id) VALUES ($1,$2)",
    )
    .bind(field)
    .bind(member)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    assert_eq!(read_state().await?, "relinquished");
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn source_tag_proof_retains_local_tag_and_relinquishes_on_holder_drift() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = port_template_wire_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    let device = binding_local_id(&state.db_pool, provider, "dcim.sites", "1").await?;
    let tag = binding_local_id(&state.db_pool, provider, "extras.tags", "1").await?;
    let status = || {
        sqlx::query_scalar::<_, String>("SELECT state FROM sync_inventory_ownership WHERE source_provider_id=$1 AND unit_kind='tag_membership' AND native_table='dcim_site' AND native_id=$2 AND member_id=$3")
        .bind(provider).bind(device).bind(tag).fetch_one(&state.db_pool)
    };
    assert_eq!(status().await?, "active");
    run_pull_direct(&state, &mock, provider, &reference).await?;
    assert_eq!(status().await?, "active");
    let local = Uuid::now_v7();
    let name = format!("local-{}", local.simple());
    sqlx::query("INSERT INTO inventory_tag(id,name,slug) VALUES ($1,$2,$2)")
        .bind(local)
        .bind(name)
        .execute(&state.db_pool)
        .await?;
    sqlx::query("UPDATE dcim_site SET tags=array_append(tags,$2) WHERE id=$1")
        .bind(device)
        .bind(local.to_string())
        .execute(&state.db_pool)
        .await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    let local_present: bool =
        sqlx::query_scalar("SELECT $2 = ANY(tags) FROM dcim_site WHERE id=$1")
            .bind(device)
            .bind(local.to_string())
            .fetch_one(&state.db_pool)
            .await?;
    let local_claimed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sync_inventory_ownership WHERE unit_kind='tag_membership' AND native_table='dcim_site' AND native_id=$1 AND member_id=$2)")
        .bind(device).bind(local).fetch_one(&state.db_pool).await?;
    assert!(local_present);
    assert!(!local_claimed);
    assert_eq!(status().await?, "relinquished");
    run_pull_direct(&state, &mock, provider, &reference).await?;
    assert_eq!(status().await?, "relinquished");
    Ok(())
}

/// Two providers carrying the same `external_id` and the same source entity get
/// distinct bindings and distinct local rows; their natural keys are made
/// unique so the row itself never collides.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn two_providers_share_external_id_without_binding_collision() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let mock = spawn_mock_netbox().await?;
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;

    let provider_a = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let provider_b = create_provider_via_api(&router, &cookie, &mock.base_url).await?;

    let reference_a = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_a,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let reference_b = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_b,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;

    // Isolate this test to sites only: importing the whole graph for two
    // providers would collide on `inventory_tag`'s globally unique slug.
    for key in source_entity_keys(&manifest) {
        mock.replace_records(&key, Vec::new()).await;
    }

    let site_a = json!({
        "id": 1,
        "created": "2020-01-01T00:00:00Z",
        "last_updated": null,
        "name": format!("Shared Name A-{}", mock.suffix),
        "slug": format!("shared-name-a-{}", mock.suffix),
        "status": { "value": "active", "label": "Active" },
        "facility": "",
        "description": "",
        "physical_address": "",
        "shipping_address": "",
        "comments": "",
        "tags": []
    });
    let site_b = json!({
        "id": 1,
        "created": "2021-01-01T00:00:00Z",
        "last_updated": "2022-01-01T00:00:00Z",
        "name": format!("Shared Name B-{}", mock.suffix),
        "slug": format!("shared-name-b-{}", mock.suffix),
        "status": { "value": "active", "label": "Active" },
        "facility": "",
        "description": "",
        "physical_address": "",
        "shipping_address": "",
        "comments": "",
        "tags": []
    });

    mock.replace_records("dcim.sites", vec![site_a]).await;
    run_pull_direct(&state, &mock, provider_a, &reference_a).await?;
    let local_a = binding_local_id(&state.db_pool, provider_a, "dcim.sites", "1").await?;

    mock.replace_records("dcim.sites", vec![site_b]).await;
    run_pull_direct(&state, &mock, provider_b, &reference_b).await?;
    let local_b = binding_local_id(&state.db_pool, provider_b, "dcim.sites", "1").await?;

    assert_ne!(
        local_a, local_b,
        "the same external id under two providers must not share a binding"
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dcim_site WHERE slug IN ($1, $2)")
        .bind(format!("shared-name-a-{}", mock.suffix))
        .bind(format!("shared-name-b-{}", mock.suffix))
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(count, 2, "both provider-local rows exist independently");
    assert_eq!(
        serde_json::to_value(site_source_dates(&state.db_pool, provider_a).await?)?,
        json!(["2020-01-01T00:00:00Z", null]),
    );
    assert_eq!(
        serde_json::to_value(site_source_dates(&state.db_pool, provider_b).await?)?,
        json!(["2021-01-01T00:00:00Z", "2022-01-01T00:00:00Z"]),
    );

    Ok(())
}

/// Unsupported job shapes are rejected before the source is read or cached.
#[tokio::test]
async fn pagination_uses_unique_identity_order_instead_of_equal_names() -> TestResult {
    use piping_backend::contexts::sync::application::inventory_pull::collect_snapshot;
    let mock = spawn_mock_netbox().await?;
    let records = (1..=205)
        .rev()
        .map(|id| json!({"id": id, "name": "same-label"}))
        .collect();
    mock.replace_records("dcim.sites", records).await;
    let registry = Arc::new(NetboxResourceRegistry::from_schema(mock.schema().clone())?);
    let client = NetboxClient::new(mock.base_url.clone(), MOCK_TOKEN.into())?;
    let entity = SourceEntity::new("dcim.sites")?;
    let source = NetboxInventorySource::new(
        NetboxRepository::new(client, registry.clone()),
        &registry,
        Uuid::now_v7(),
        vec![entity.clone()],
        100,
    )?;
    let snapshot = collect_snapshot(&source, &[entity], None).await?.snapshot;
    let identities: std::collections::HashSet<_> = snapshot
        .records
        .iter()
        .map(|record| record.identity.external_id.as_str())
        .collect();
    assert_eq!(snapshot.records.len(), 205);
    assert_eq!(
        identities.len(),
        205,
        "paging must preserve every identity across tied names"
    );
    assert_eq!(mock.data_get_count(), 3);
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
async fn collector_rejects_count_drift_from_real_source_pages() -> TestResult {
    use piping_backend::contexts::sync::application::inventory_pull::collect_snapshot;
    let mock = spawn_mock_netbox().await?;
    mock.replace_records("dcim.sites", vec![json!({"id": 1}), json!({"id": 2})])
        .await;
    mock.state.drift_count.store(true, Ordering::SeqCst);
    let registry = Arc::new(NetboxResourceRegistry::from_schema(mock.schema().clone())?);
    let client = NetboxClient::new(mock.base_url.clone(), MOCK_TOKEN.into())?;
    let entity = SourceEntity::new("dcim.sites")?;
    let source = NetboxInventorySource::new(
        NetboxRepository::new(client, registry.clone()),
        &registry,
        Uuid::now_v7(),
        vec![entity.clone()],
        1,
    )?;
    assert!(collect_snapshot(&source, &[entity], None).await.is_err());
    assert_eq!(mock.data_get_count(), 2);
    Ok(())
}

/// A completed live pull proves the area's census; an interrupted one proves
/// nothing about it (PIP-471).
///
/// The second run reads the first Site page with changed fields over the real
/// wire and then breaks on the second page: the mock reports one record more
/// than the page it already served, which only happens once `offset > 0`. The
/// failed run must be reported as `unknown`/`read_not_completed`, the area's
/// census must stay on the earlier full run with that run's counted resources,
/// and nothing the interrupted read saw may reach the local inventory.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn interrupted_second_page_fails_the_run_and_keeps_the_confirmed_census() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;

    // Two Site rows, read one per page, and an observed (not withheld) optional
    // plugin namespace so a completed run can prove the whole area. Every other
    // resource stays empty, so no tag edge points outside this bounded graph.
    let mut manifest = generation_site_manifest(&state, &suffix)?;
    {
        let resources = manifest["resources"]
            .as_object_mut()
            .ok_or("missing manifest resources")?;
        let first_site = resources
            .get(InventoryEntity::Site.source_key())
            .and_then(|resource| resource["records"].get(0))
            .cloned()
            .ok_or("missing Site fixture")?;
        let mut second_site = first_site.clone();
        second_site["id"] = json!(2);
        second_site["name"] = json!(format!(
            "{}-second",
            first_site["name"].as_str().ok_or("site name")?
        ));
        second_site["slug"] = json!(format!(
            "{}-second",
            first_site["slug"].as_str().ok_or("site slug")?
        ));
        resources
            .get_mut(InventoryEntity::Site.source_key())
            .ok_or("missing Site resource")?["records"] = json!([first_site, second_site]);
        for collection in [
            "application-roles",
            "applications",
            "dataflow-groups",
            "dataflows",
            "objectalias",
        ] {
            resources.insert(format!("data-flows.{collection}"), json!({ "records": [] }));
        }
    }
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    set_plugin_schema(&mock, true);
    let provider =
        create_provider_via_api_with_page_size(&router, &cookie, &mock.base_url, 1).await?;
    let document = fixture_mapping_document(
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )?;
    let reference =
        persist_mapping_config(&state.repositories.sync_mapping_configurations, &document).await?;

    // Run one: a complete live traversal of both pages.
    let (completed_status, completed_body) = tokio::time::timeout(
        Duration::from_secs(60),
        post_sync_job(&router, &cookie, provider, &reference),
    )
    .await
    .map_err(|_| "the completed pull did not finish within 60s")??;
    assert_eq!(
        completed_status,
        StatusCode::OK,
        "the live pull failed: {}",
        serde_json::to_string(&completed_body).unwrap_or_default()
    );
    assert_eq!(completed_body["status"].as_str(), Some("completed"));
    let completed_run = completed_body["id"]
        .as_str()
        .ok_or("completed run id")?
        .to_string();
    assert_eq!(
        completed_body["coverage"]["state"],
        json!("complete"),
        "an observed, fully traversed area is complete: {completed_body}"
    );
    let census = completed_body["census"].clone();
    assert_eq!(census["state"], json!("confirmed"), "{census}");
    assert_eq!(census["observation"]["run_id"], json!(completed_run));
    let site_counts = census["observation"]["resources"]
        .as_array()
        .ok_or("census resources")?
        .iter()
        .find(|count| count["entity"] == json!(InventoryEntity::Site.source_key()))
        .cloned()
        .ok_or("census has no Site count")?;
    assert_eq!(
        site_counts,
        json!({ "entity": "dcim.sites", "pages": 2, "records": 2 }),
        "the census counts what the two-page read proved: {census}"
    );

    // Change the record the first page serves, then make the source contradict
    // its own count on the second page.
    let site_id = binding_local_id(&state.db_pool, provider, "dcim.sites", "1").await?;
    let committed_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id = $1")
        .bind(site_id)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(
        binding_count(&state.db_pool, provider).await?,
        2,
        "the completed run bound both Site rows"
    );
    let site_reads_before = mock.requested("/api/dcim/sites/").await;
    let mut sites = mock.records("dcim.sites").await;
    let changed_name = format!("Interrupted Site-{}", unique_suffix());
    sites[0]["name"] = json!(changed_name);
    mock.replace_records("dcim.sites", sites).await;
    mock.state.drift_count.store(true, Ordering::SeqCst);

    // Run two: the first page is served with the changed field, the second page
    // contradicts the count already observed for this collection.
    let (interrupted_status, interrupted_body) = tokio::time::timeout(
        Duration::from_secs(60),
        post_sync_job(&router, &cookie, provider, &reference),
    )
    .await
    .map_err(|_| "the interrupted pull did not finish within 60s")??;
    assert_eq!(
        interrupted_status,
        StatusCode::BAD_REQUEST,
        "a page traversal that contradicts its own count fails the run: {interrupted_body}"
    );
    assert!(
        interrupted_body["message"]
            .as_str()
            .is_some_and(|message| message.contains("count changed during pagination")),
        "the run failed on the second page's contradicting count: {interrupted_body}"
    );
    assert_eq!(
        mock.requested("/api/dcim/sites/").await - site_reads_before,
        2,
        "the interrupted run read the changed first page and then the second page"
    );
    assert_eq!(
        mock.records("dcim.sites").await[0]["name"],
        json!(changed_name),
        "the served first page carried the changed field"
    );

    // The newest run is the failed one, and its read proves nothing.
    let latest_path = format!("/api/v1/sync/jobs/latest?provider_id={provider}");
    let (latest_status, latest_bytes) =
        request(&router, "GET", &latest_path, None, Some(&cookie)).await?;
    assert_eq!(latest_status, StatusCode::OK);
    let latest: Value = serde_json::from_slice(&latest_bytes)?;
    let failed_run = latest["id"].as_str().ok_or("failed run id")?.to_string();
    assert_ne!(failed_run, completed_run, "the newest run is not the first");
    assert_eq!(latest["status"], json!("failed"), "{latest}");
    assert_eq!(
        latest["coverage"]["state"],
        json!("unknown"),
        "a run that did not finish its read proves no coverage: {latest}"
    );
    assert_eq!(
        latest["coverage"]["reasons"],
        json!(["read_not_completed"]),
        "{latest}"
    );
    assert_eq!(
        latest["census"], census,
        "the area's census stays on the earlier full run: {latest}"
    );
    assert_eq!(
        latest["census"]["observation"]["run_id"],
        json!(completed_run)
    );

    // The addressed read of that same run answers the same evidence.
    let (detail_status, detail_bytes) = request(
        &router,
        "GET",
        &format!("/api/v1/sync/jobs/{failed_run}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(detail_status, StatusCode::OK);
    let detail: Value = serde_json::from_slice(&detail_bytes)?;
    assert_eq!(detail["status"], json!("failed"));
    assert_eq!(detail["coverage"], latest["coverage"]);
    assert_eq!(
        detail["census"], census,
        "the addressed run reports the same confirmed census: {detail}"
    );

    // The interrupted read committed nothing and wrote nothing to the source.
    let stored_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id = $1")
        .bind(site_id)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(
        stored_name, committed_name,
        "the interrupted run must not apply the field it read"
    );
    let second_site_id = binding_local_id(&state.db_pool, provider, "dcim.sites", "2").await?;
    let second_site_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id = $1")
        .bind(second_site_id)
        .fetch_one(&state.db_pool)
        .await?;
    assert!(
        second_site_name.ends_with("-second"),
        "the second page's Site keeps the row the completed run bound: {second_site_name}"
    );
    assert_eq!(binding_count(&state.db_pool, provider).await?, 2);
    assert_eq!(completed_jobs(&state.db_pool, provider).await?, 1);
    assert_eq!(failed_jobs(&state.db_pool, provider).await?, 1);
    assert_eq!(
        mock.write_count(),
        0,
        "the pull must never POST/PATCH/DELETE the source"
    );
    Ok(())
}

#[tokio::test]
async fn collector_uses_parent_counts_for_observed_port_mappings() -> TestResult {
    use piping_backend::contexts::sync::application::inventory_pull::collect_snapshot;
    let suffix = unique_suffix();
    let mut manifest = synthetic_manifest(&suffix)?;
    manifest["resources"]["dcim.front-port-templates"] = json!({
        "api_path": "/api/dcim/front-port-templates/",
        "records": [{"id": 1, "name": "front", "device_type": 7, "module_type": null,
            "rear_ports": [
                {"position": 1, "rear_port": 11, "rear_port_position": 1},
                {"position": 2, "rear_port": 12, "rear_port_position": 1}
            ]}]
    });
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let registry = Arc::new(NetboxResourceRegistry::from_schema(mock.schema().clone())?);
    let client = NetboxClient::new(mock.base_url.clone(), MOCK_TOKEN.into())?;
    let parent = SourceEntity::new("dcim.front-port-templates")?;
    let derived = SourceEntity::new("dcim.port-template-mappings")?;
    let entities = vec![parent.clone(), derived.clone()];
    let source = NetboxInventorySource::new(
        NetboxRepository::new(client, registry.clone()),
        &registry,
        Uuid::now_v7(),
        entities.clone(),
        1,
    )?;
    let snapshot = collect_snapshot(&source, &entities, None).await?.snapshot;
    assert_eq!(
        snapshot
            .records
            .iter()
            .filter(|r| r.entity() == &parent)
            .count(),
        1
    );
    assert_eq!(
        snapshot
            .records
            .iter()
            .filter(|r| r.entity() == &derived)
            .count(),
        2
    );
    assert!(snapshot.coverage.is_some());
    assert_eq!(mock.data_get_count(), 1);
    mock.replace_records(
        "dcim.front-port-templates",
        vec![json!({
            "id": 1, "device_type": 7, "module_type": null,
            "rear_ports": [
                {"position": 1, "rear_port": 11, "rear_port_position": 1},
                {"position": 1, "rear_port": 12, "rear_port_position": 1}
            ]
        })],
    )
    .await;
    let client = NetboxClient::new(mock.base_url.clone(), MOCK_TOKEN.into())?;
    let source = NetboxInventorySource::new(
        NetboxRepository::new(client, registry.clone()),
        &registry,
        Uuid::now_v7(),
        entities.clone(),
        1,
    )?;
    assert!(collect_snapshot(&source, &entities, None).await.is_err());
    mock.replace_records(
        "dcim.front-port-templates",
        vec![json!({
            "id": 1, "device_type": 7, "module_type": null
        })],
    )
    .await;
    let client = NetboxClient::new(mock.base_url.clone(), MOCK_TOKEN.into())?;
    let source = NetboxInventorySource::new(
        NetboxRepository::new(client, registry.clone()),
        &registry,
        Uuid::now_v7(),
        entities.clone(),
        1,
    )?;
    assert!(collect_snapshot(&source, &entities, None).await.is_err());
    Ok(())
}

fn vlan_group_manifest(state: &AppState, suffix: &str) -> Result<Value, TestError> {
    let mut manifest = generation_manifest(state, suffix)?;
    manifest["resources"]["ipam.vlan-groups"] = json!({
        "api_path": "/api/ipam/vlan-groups/",
        "records": [{
            "id": 101, "name": format!("group-{suffix}"),
            "slug": format!("group-{suffix}"), "vid_ranges": [[100, 150]],
            "scope_type": "dcim.site", "scope": {"id": 1},
            "description": "", "comments": "", "tags": [], "vlan_count": 1,
            "total_vlan_ids": 51, "utilization": "1.96"
        }]
    });
    manifest["resources"]["ipam.vlans"] = json!({
        "api_path": "/api/ipam/vlans/",
        "records": [{
            "id": 102, "vid": 100, "name": format!("vlan-{suffix}"),
            "status": {"value": "active", "label": "Active"},
            "group": {"id": 101}, "description": "", "comments": "", "tags": []
        }]
    });
    Ok(manifest)
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn vlan_group_import_persists_inclusive_ranges_scope_and_membership() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = vlan_group_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    let pool = &state.db_pool;
    let group = binding_local_id(pool, provider, "ipam.vlan-groups", "101").await?;
    let vlan = binding_local_id(pool, provider, "ipam.vlans", "102").await?;
    let site = binding_local_id(pool, provider, "dcim.sites", "1").await?;
    let site_type = content_type_id(pool, "dcim", "site").await?;
    let (ranges, count, scope, scope_type): (Vec<String>, i64, Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("SELECT vid_ranges::text[], _total_vlan_ids, scope_id, scope_type_id FROM ipam_vlangroup WHERE id=$1")
            .bind(group).fetch_one(pool).await?;
    assert_eq!(ranges, vec!["[100,151)".to_string()]);
    assert_eq!(count, 51);
    assert_eq!((scope, scope_type), (Some(site), Some(site_type)));
    let group_id: Option<Uuid> = sqlx::query_scalar("SELECT group_id FROM ipam_vlan WHERE id=$1")
        .bind(vlan)
        .fetch_one(pool)
        .await?;
    assert_eq!(group_id, Some(group));
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlan WHERE group_id=$1")
        .bind(group)
        .fetch_one(pool)
        .await?;
    assert_eq!(members, 1);
    run_pull_direct(&state, &mock, provider, &reference).await?;
    assert_eq!(
        binding_local_id(pool, provider, "ipam.vlan-groups", "101").await?,
        group
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn vlan_group_import_rejects_scope_companion_and_count_drift_atomically() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = vlan_group_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let mapping = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, provider, &mapping).await?;
    let group = binding_local_id(&state.db_pool, provider, "ipam.vlan-groups", "101").await?;
    let before: Value = sqlx::query_scalar("SELECT to_jsonb(g) FROM ipam_vlangroup g WHERE id=$1")
        .bind(group)
        .fetch_one(&state.db_pool)
        .await?;
    let identity = generation_identity(&state.db_pool, provider).await?;
    let original = mock.records("ipam.vlan-groups").await;
    for (projection, scope_type, raw_id) in [
        (Some(Value::Null), json!("dcim.site"), json!(1)),
        (Some(json!({"id":1})), Value::Null, json!(1)),
        (Some(json!({"id":1})), json!("dcim.site"), json!(2)),
        (None, json!("dcim.site"), json!(1)),
    ] {
        let mut records = original.clone();
        if let Some(projection) = projection {
            records[0]["scope"] = projection;
        } else {
            records[0]
                .as_object_mut()
                .ok_or("group missing")?
                .remove("scope");
        }
        records[0]["scope_type"] = scope_type;
        records[0]["scope_id"] = raw_id;
        mock.replace_records("ipam.vlan-groups", records).await;
        let refusal = run_pull_direct(&state, &mock, provider, &mapping)
            .await
            .expect_err("inconsistent scope must refuse")
            .to_string();
        assert!(
            refusal.contains("ipam.vlan-groups") && refusal.contains("scope"),
            "unexpected refusal: {refusal}"
        );
        let after: Value =
            sqlx::query_scalar("SELECT to_jsonb(g) FROM ipam_vlangroup g WHERE id=$1")
                .bind(group)
                .fetch_one(&state.db_pool)
                .await?;
        assert_eq!(after, before);
        assert_eq!(
            generation_identity(&state.db_pool, provider).await?,
            identity
        );
    }
    let mut records = original.clone();
    records[0]["vlan_count"] = json!(2);
    mock.replace_records("ipam.vlan-groups", records).await;
    let refusal = run_pull_direct(&state, &mock, provider, &mapping)
        .await
        .expect_err("count drift must refuse")
        .to_string();
    assert!(
        refusal.contains("vlan_count"),
        "unexpected refusal: {refusal}"
    );
    assert_eq!(
        generation_identity(&state.db_pool, provider).await?,
        identity
    );
    let mut records = original;
    records[0]["scope"] = Value::Null;
    records[0]["scope_type"] = Value::Null;
    records[0]["scope_id"] = Value::Null;
    mock.replace_records("ipam.vlan-groups", records).await;
    run_pull_direct(&state, &mock, provider, &mapping).await?;
    let cleared: bool = sqlx::query_scalar(
        "SELECT scope_id IS NULL AND scope_type_id IS NULL FROM ipam_vlangroup WHERE id=$1",
    )
    .bind(group)
    .fetch_one(&state.db_pool)
    .await?;
    assert!(cleared);
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn vlan_group_import_utilization_is_validated_against_mapped_membership() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = vlan_group_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let mapping = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let original = mock.records("ipam.vlan-groups").await;
    for bad in [
        json!("11.76"),
        json!("NaN"),
        json!("1.9599"),
        json!({}),
        Value::Null,
    ] {
        let mut records = original.clone();
        records[0]["utilization"] = bad;
        mock.replace_records("ipam.vlan-groups", records).await;
        let refusal = run_pull_direct(&state, &mock, provider, &mapping)
            .await
            .expect_err("invalid utilization must refuse")
            .to_string();
        assert!(
            refusal.contains("utilization") && refusal.contains("field_value_invalid"),
            "unexpected refusal: {refusal}"
        );
        assert_eq!(binding_count(&state.db_pool, provider).await?, 0);
    }
    mock.replace_records("ipam.vlan-groups", original.clone())
        .await;
    run_pull_direct(&state, &mock, provider, &mapping).await?;
    let before = generation_identity(&state.db_pool, provider).await?;
    let mut changed = original;
    changed[0]["utilization"] = json!("11.76");
    mock.replace_records("ipam.vlan-groups", changed).await;
    assert!(
        run_pull_direct(&state, &mock, provider, &mapping)
            .await
            .is_err()
    );
    assert_eq!(generation_identity(&state.db_pool, provider).await?, before);
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn vlan_group_import_rejects_missing_and_invalid_ranges_atomically() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = vlan_group_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let original = mock.records("ipam.vlan-groups").await;
    for ranges in [None, Some(json!([[150, 100]])), Some(json!([[0, 4096]]))] {
        let mut records = original.clone();
        match ranges {
            Some(value) => records[0]["vid_ranges"] = value,
            None => {
                records[0]
                    .as_object_mut()
                    .ok_or("group is not an object")?
                    .remove("vid_ranges");
            }
        }
        mock.replace_records("ipam.vlan-groups", records).await;
        let error = run_pull_direct(&state, &mock, provider, &reference)
            .await
            .expect_err("invalid ranges must block import");
        let refusal = error.to_string();
        assert!(
            refusal.contains("ipam.vlan-groups") && refusal.contains("vid_ranges"),
            "unexpected refusal: {refusal}"
        );
        assert_eq!(binding_count(&state.db_pool, provider).await?, 0);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn vlan_group_import_does_not_adopt_native_group() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let mut manifest = vlan_group_manifest(&state, &suffix)?;
    for resource in manifest["resources"]
        .as_object_mut()
        .ok_or("resources missing")?
        .values_mut()
    {
        resource["records"] = json!([]);
    }
    manifest["resources"]["ipam.vlan-groups"]["records"] = json!([{
        "id": 101, "name": format!("group-{suffix}"), "slug": format!("group-{suffix}"),
        "vid_ranges": [[100, 150]], "description": "", "comments": "", "tags": []
    }]);
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let config = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let group = piping_backend::contexts::sync::domain::inventory_sync::InventoryIdentity {
        domain_id: provider,
        entity: InventoryEntity::VlanGroup,
        external_id: "101".into(),
    }
    .local_id();
    sqlx::query("INSERT INTO ipam_vlangroup (id,name,slug,description,comments,custom_field_data,vid_ranges,_total_vlan_ids) VALUES ($1,$2,$3,'','','{}'::jsonb,ARRAY[]::int4range[],0)")
        .bind(group).bind(format!("native-{suffix}")).bind(format!("native-{suffix}"))
        .execute(&state.db_pool).await?;
    let error = run_pull_direct(&state, &mock, provider, &config)
        .await
        .expect_err("native group must not be adopted");
    let refusal = error.to_string();
    assert!(
        refusal.contains("target_bindings_invalid") && refusal.contains("binding.local_id"),
        "unexpected refusal: {refusal}"
    );
    assert_eq!(binding_count(&state.db_pool, provider).await?, 0);
    let name: String = sqlx::query_scalar("SELECT name FROM ipam_vlangroup WHERE id=$1")
        .bind(group)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(name, format!("native-{suffix}"));
    Ok(())
}

/// E::VlanGroup import admission reaches the generic scope reference decisions:
/// EXECUTE+READ without an object Create persists no Group row or binding while
/// the bound Site prerequisite baseline survives, an allowed Create binds the
/// actual local scope pair, a changed scope the caller may not read and an
/// object Update deny both leave the pair and scalars untouched, and an
/// inconsistent scope triple or an invalid range still fails closed before any
/// write.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn vlan_group_import_admission_and_scope_authority() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let mut manifest = vlan_group_manifest(&state, &suffix)?;
    // A second site exists in the source from the first run, so a later scope
    // change needs only its READ right, never a new Site create.
    manifest["resources"]["dcim.sites"]["records"]
        .as_array_mut()
        .ok_or("site records missing")?
        .push(json!({
            "id": 2, "name": format!("site-two-{suffix}"), "slug": format!("site-two-{suffix}"),
            "status": {"value": "active", "label": "Active"}, "facility": "",
            "description": "", "physical_address": "", "shipping_address": "",
            "comments": "", "tags": []
        }));
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let pool = &state.db_pool;

    // 1. The allowed Create binds the actual local scope pair and keeps the
    // source range capability as the sync engine stores it.
    let (_, _, allowed_context) = restricted_import_context(&state, &broad_import_grants()).await?;
    run_pull_direct_as(&state, &mock, provider, &reference, allowed_context).await?;
    let site = binding_local_id(pool, provider, "dcim.sites", "1").await?;
    let second_site = binding_local_id(pool, provider, "dcim.sites", "2").await?;
    let site_type = content_type_id(pool, "dcim", "site").await?;
    let group = binding_local_id(pool, provider, "ipam.vlan-groups", "101").await?;
    let bound: (Vec<String>, i64, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT vid_ranges::text[], _total_vlan_ids, scope_id, scope_type_id \
         FROM ipam_vlangroup WHERE id=$1",
    )
    .bind(group)
    .fetch_one(pool)
    .await?;
    assert_eq!(bound.0, vec!["[100,151)".to_string()]);
    assert_eq!(bound.1, 51, "the source range capacity is stored unchanged");
    assert_eq!(
        (bound.2, bound.3),
        (Some(site), Some(site_type)),
        "the imported scope is the real local Site row and its content type"
    );
    let baseline_bindings = binding_count(pool, provider).await?;
    assert!(baseline_bindings > 0);
    let baseline_row: Value =
        sqlx::query_scalar("SELECT to_jsonb(g) FROM ipam_vlangroup g WHERE id=$1")
            .bind(group)
            .fetch_one(pool)
            .await?;

    // 2. EXECUTE+READ without an object Create: the new Group persists no row and
    // no binding, and the Site prerequisite baseline is preserved.
    let mut source = mock.records("ipam.vlan-groups").await;
    source.push(json!({
        "id": 103, "name": format!("group-two-{suffix}"), "slug": format!("group-two-{suffix}"),
        "vid_ranges": [[200, 210]], "scope_type": "dcim.site", "scope": {"id": 1},
        "description": "", "comments": "", "tags": []
    }));
    mock.replace_records("ipam.vlan-groups", source.clone())
        .await;
    let (_, _, read_only) = restricted_import_context(
        &state,
        &[
            (json!(["EXECUTE"]), json!(["inventory:*"])),
            (json!(["READ"]), json!(["inventory:*"])),
        ],
    )
    .await?;
    let refusal = run_pull_direct_as(&state, &mock, provider, &reference, read_only)
        .await
        .expect_err("a Group create needs its own Create grant");
    assert!(matches!(refusal, AppError::Forbidden(_)), "{refusal:?}");
    assert_eq!(binding_count(pool, provider).await?, baseline_bindings);
    let group_two_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_vlangroup WHERE name=$1")
            .bind(format!("group-two-{suffix}"))
            .fetch_one(pool)
            .await?;
    assert_eq!(group_two_rows, 0, "a refused import persists no Group row");
    assert_eq!(
        binding_local_id(pool, provider, "dcim.sites", "1").await?,
        site,
        "the Site prerequisite binding is preserved"
    );

    // 3. A changed scope the caller may not read refuses the whole request: the
    // Group pairing is not written and the Site is not bound either.
    source[1]["scope"] = json!({"id": 2});
    mock.replace_records("ipam.vlan-groups", source.clone())
        .await;
    let second_site_id =
        piping_backend::contexts::sync::domain::inventory_sync::InventoryIdentity {
            domain_id: provider,
            entity: InventoryEntity::Site,
            external_id: "2".into(),
        }
        .local_id();
    let (_, role, scoped_context) =
        restricted_import_context(&state, &broad_import_grants()).await?;
    insert_import_policy(
        pool,
        role,
        "deny",
        json!(["READ"]),
        json!([format!("inventory:{second_site_id}")]),
        None,
    )
    .await?;
    bump_import_policy_cache().await?;
    let refusal = run_pull_direct_as(&state, &mock, provider, &reference, scoped_context)
        .await
        .expect_err("an unreadable new scope must refuse the import");
    assert!(matches!(refusal, AppError::Forbidden(_)), "{refusal:?}");
    assert_eq!(binding_count(pool, provider).await?, baseline_bindings);
    let group_two_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_vlangroup WHERE name=$1")
            .bind(format!("group-two-{suffix}"))
            .fetch_one(pool)
            .await?;
    assert_eq!(
        group_two_rows, 0,
        "a refused changed scope persists nothing"
    );
    assert_eq!(
        binding_local_id(pool, provider, "dcim.sites", "1").await?,
        site,
        "the bound prerequisite is untouched by the refusal"
    );
    assert_eq!(
        binding_local_id(pool, provider, "ipam.vlan-groups", "101").await?,
        group
    );

    // 4. The same record with a readable scope binds the real local pair.
    source[1]["scope"] = json!({"id": 1});
    mock.replace_records("ipam.vlan-groups", source.clone())
        .await;
    let (_, _, allowed_again) = restricted_import_context(&state, &broad_import_grants()).await?;
    run_pull_direct_as(&state, &mock, provider, &reference, allowed_again.clone()).await?;
    let group_two = binding_local_id(pool, provider, "ipam.vlan-groups", "103").await?;
    let bound_two: (Vec<String>, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT vid_ranges::text[], scope_id, scope_type_id FROM ipam_vlangroup WHERE id=$1",
    )
    .bind(group_two)
    .fetch_one(pool)
    .await?;
    assert_eq!(bound_two.0, vec!["[200,211)".to_string()]);
    assert_eq!((bound_two.1, bound_two.2), (Some(site), Some(site_type)));

    // 5. An inconsistent scope triple is validation, not a policy denial, and it
    // writes nothing.
    let group_two_row: Value =
        sqlx::query_scalar("SELECT to_jsonb(g) FROM ipam_vlangroup g WHERE id=$1")
            .bind(group_two)
            .fetch_one(pool)
            .await?;
    let bindings_after_allowed = binding_count(pool, provider).await?;
    let mut inconsistent = source.clone();
    inconsistent[1]["scope"] = json!({"id": 1});
    inconsistent[1]["scope_type"] = json!("dcim.site");
    inconsistent[1]["scope_id"] = json!(2);
    mock.replace_records("ipam.vlan-groups", inconsistent).await;
    let (_, _, checker) = restricted_import_context(&state, &broad_import_grants()).await?;
    let refusal = run_pull_direct_as(&state, &mock, provider, &reference, checker)
        .await
        .expect_err("an inconsistent scope triple must refuse");
    assert!(matches!(refusal, AppError::Validation(_)), "{refusal:?}");
    let message = refusal.to_string();
    assert!(
        message.contains("ipam.vlan-groups") && message.contains("scope"),
        "unexpected scope refusal: {message}"
    );
    assert_eq!(binding_count(pool, provider).await?, bindings_after_allowed);
    let unchanged: Value =
        sqlx::query_scalar("SELECT to_jsonb(g) FROM ipam_vlangroup g WHERE id=$1")
            .bind(group_two)
            .fetch_one(pool)
            .await?;
    assert_eq!(unchanged, group_two_row, "a refused triple mutates nothing");

    // 6. An invalid range is the same kind of refusal, still before any write.
    let mut invalid_range = source.clone();
    invalid_range[1]["vid_ranges"] = json!([[150, 100]]);
    mock.replace_records("ipam.vlan-groups", invalid_range)
        .await;
    let refusal = run_pull_direct_as(&state, &mock, provider, &reference, allowed_again)
        .await
        .expect_err("an invalid range must refuse the import");
    assert!(matches!(refusal, AppError::Validation(_)), "{refusal:?}");
    assert!(
        refusal.to_string().contains("vid_ranges"),
        "unexpected range refusal: {refusal}"
    );
    assert_eq!(binding_count(pool, provider).await?, bindings_after_allowed);
    let unchanged: Value =
        sqlx::query_scalar("SELECT to_jsonb(g) FROM ipam_vlangroup g WHERE id=$1")
            .bind(group_two)
            .fetch_one(pool)
            .await?;
    assert_eq!(unchanged, group_two_row, "a refused range mutates nothing");

    // 7. An object Update deny refuses the admitted update and leaves the stored
    // scalars and the bound pair untouched.
    let mut renamed = source.clone();
    renamed[1]["name"] = json!(format!("group-two-renamed-{suffix}"));
    mock.replace_records("ipam.vlan-groups", renamed).await;
    let (_, update_role, update_denied) =
        restricted_import_context(&state, &broad_import_grants()).await?;
    insert_import_policy(
        pool,
        update_role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "ipam.vlangroup"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let refusal = run_pull_direct_as(&state, &mock, provider, &reference, update_denied)
        .await
        .expect_err("an object Update deny must refuse the import");
    assert!(matches!(refusal, AppError::Forbidden(_)), "{refusal:?}");
    let after_deny: (String, Option<Uuid>, Vec<String>, i64) = sqlx::query_as(
        "SELECT name, scope_id, vid_ranges::text[], _total_vlan_ids FROM ipam_vlangroup WHERE id=$1",
    )
    .bind(group_two)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        after_deny,
        (
            format!("group-two-{suffix}"),
            Some(site),
            vec!["[200,211)".to_string()],
            11
        ),
        "a refused update keeps its name, pair, ranges and capability"
    );
    assert_eq!(
        binding_count(pool, provider).await?,
        bindings_after_allowed,
        "the pull binding set is unchanged by the refusal"
    );
    assert_eq!(
        binding_local_id(pool, provider, "dcim.sites", "1").await?,
        site
    );
    assert_eq!(
        binding_local_id(pool, provider, "dcim.sites", "2").await?,
        second_site
    );
    assert_eq!(baseline_row["name"], json!(format!("group-{suffix}")));
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn unknown_populated_source_field_blocks_the_whole_import() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let mock = spawn_mock_netbox().await?;
    let provider_id = seed_provider_row(&state.db_pool).await?;
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let mut sites = mock.records("dcim.sites").await;
    sites[0]["mystery_business_field"] = json!("must not disappear");
    mock.replace_records("dcim.sites", sites).await;
    let error = run_pull_direct(&state, &mock, provider_id, &reference)
        .await
        .expect_err("unrepresented data must block the pull");
    let findings = pull_validation_findings(&error, "inventory_preflight:preparation_blocked");
    assert!(
        findings
            .iter()
            .any(|finding| finding.code == FindingCode::FieldUnsupported
                && finding.entity.as_deref() == Some("dcim.sites")
                && finding.record_identity_sha256.as_deref() == Some(digest(b"1").as_str())
                && finding.field_path.as_deref()
                    == Some(format!("sha256:{}", digest(b"mystery_business_field")).as_str()))
    );
    assert!(!error.to_string().contains("must not disappear"));
    assert_eq!(binding_count(&state.db_pool, provider_id).await?, 0);
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn tag_uuid_binding_rename_omission_clear_and_invalid_input_are_atomic() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let mock = spawn_mock_netbox().await?;
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let provider_id = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let pool = &state.db_pool;
    let site_id = binding_local_id(pool, provider_id, "dcim.sites", "1").await?;
    let original_id = binding_local_id(pool, provider_id, "extras.tags", "1").await?;
    let arbitrary_id = Uuid::now_v7();
    let mut transaction = pool.begin().await?;
    let slug: String = sqlx::query_scalar("SELECT slug FROM inventory_tag WHERE id=$1")
        .bind(original_id)
        .fetch_one(&mut *transaction)
        .await?;
    sqlx::query("UPDATE inventory_tag SET slug=$2 WHERE id=$1")
        .bind(original_id)
        .bind(format!("retired-{}", original_id.simple()))
        .execute(&mut *transaction)
        .await?;
    // Preserve the old catalog row and its current references while seeding a
    // source-owned binding whose UUID was not allocated by this importer.
    sqlx::query("INSERT INTO inventory_tag SELECT (jsonb_populate_record(NULL::inventory_tag, to_jsonb(original) || jsonb_build_object('id',$2::uuid,'slug',$3::text))).* FROM inventory_tag original WHERE id=$1")
        .bind(original_id).bind(arbitrary_id).bind(slug).execute(&mut *transaction).await?;
    let rebound = sqlx::query("UPDATE sync_inventory_binding SET local_id=$3 WHERE domain_id=$1 AND source_entity='extras.tags' AND external_id='1' AND local_id=$2")
        .bind(provider_id).bind(original_id).bind(arbitrary_id).execute(&mut *transaction).await?;
    assert_eq!(rebound.rows_affected(), 1);
    transaction.commit().await?;

    let mut definitions = mock.records("extras.tags").await;
    definitions[0]["name"] = json!(format!("Renamed-{}", mock.suffix));
    definitions[0]["slug"] = json!(format!("renamed-{}", mock.suffix));
    mock.replace_records("extras.tags", definitions).await;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    assert_eq!(
        binding_local_id(pool, provider_id, "extras.tags", "1").await?,
        arbitrary_id
    );
    let tags: Vec<String> = sqlx::query_scalar("SELECT tags FROM dcim_site WHERE id=$1")
        .bind(site_id)
        .fetch_one(pool)
        .await?;
    assert_eq!(tags, vec![arbitrary_id.to_string()]);

    let mut sites = mock.records("dcim.sites").await;
    let site = sites
        .iter_mut()
        .find(|row| row["id"] == 1)
        .ok_or("site missing")?;
    site.as_object_mut()
        .ok_or("site is not an object")?
        .remove("tags");
    mock.replace_records("dcim.sites", sites.clone()).await;
    let definitions = mock.records("extras.tags").await;
    let mut with_second_tag = definitions.clone();
    let mut second_tag = definitions[0].clone();
    second_tag["id"] = json!(2);
    second_tag["name"] = json!(format!("Second-{}", mock.suffix));
    second_tag["slug"] = json!(format!("second-{}", mock.suffix));
    with_second_tag.push(second_tag);
    mock.replace_records("extras.tags", with_second_tag).await;
    let mut memberships = mock.records("extras.tagged-objects").await;
    for edge in &mut memberships {
        if edge["object_type"] == "dcim.site" && edge["object_id"] == 1 {
            edge["tag"] = json!({"id": 2});
        }
    }
    mock.replace_records("extras.tagged-objects", memberships.clone())
        .await;
    let completed_before = completed_jobs(pool, provider_id).await?;
    let bindings_before = binding_count(pool, provider_id).await?;
    let error = run_pull_direct(&state, &mock, provider_id, &reference)
        .await
        .expect_err("omission cannot prove a new positive edge matches the stored Tag1 array");
    let findings = pull_validation_findings(&error, "inventory_preflight:preparation_blocked");
    assert!(findings.iter().any(|finding| finding.code
        == FindingCode::AnalysisDependencyUnavailable
        && finding.field_path.as_deref() == Some("tags.graph.actual")));
    assert_eq!(completed_jobs(pool, provider_id).await?, completed_before);
    assert_eq!(binding_count(pool, provider_id).await?, bindings_before);
    let unchanged: Vec<String> = sqlx::query_scalar("SELECT tags FROM dcim_site WHERE id=$1")
        .bind(site_id)
        .fetch_one(pool)
        .await?;
    assert_eq!(unchanged, tags);
    // Only omission without a positively observed site edge may preserve.
    mock.replace_records("extras.tags", definitions).await;
    memberships.retain(|edge| !(edge["object_type"] == "dcim.site" && edge["object_id"] == 1));
    mock.replace_records("extras.tagged-objects", memberships)
        .await;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let preserved: Vec<String> = sqlx::query_scalar("SELECT tags FROM dcim_site WHERE id=$1")
        .bind(site_id)
        .fetch_one(pool)
        .await?;
    assert_eq!(preserved, tags);
    let initial_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id=$1")
        .bind(site_id)
        .fetch_one(pool)
        .await?;
    for invalid in [
        json!(null),
        json!(["edge"]),
        json!([{"slug": "edge"}]),
        json!([{"id": 999999}]),
        json!([{"id": 1}, {"id": 1}]),
    ] {
        let site = sites
            .iter_mut()
            .find(|row| row["id"] == 1)
            .ok_or("site missing")?;
        site["tags"] = invalid;
        site["name"] = json!("must-not-commit-tag-failure");
        mock.replace_records("dcim.sites", sites.clone()).await;
        run_pull_direct(&state, &mock, provider_id, &reference)
            .await
            .expect_err("invalid tags must block the complete pull");
        let stored: (String, Vec<String>) =
            sqlx::query_as("SELECT name,tags FROM dcim_site WHERE id=$1")
                .bind(site_id)
                .fetch_one(pool)
                .await?;
        assert_eq!(stored, (initial_name.clone(), tags.clone()));
    }
    let site = sites
        .iter_mut()
        .find(|row| row["id"] == 1)
        .ok_or("site missing")?;
    site["tags"] = json!([]);
    site["name"] = json!(initial_name);
    mock.replace_records("dcim.sites", sites).await;
    let memberships = mock
        .records("extras.tagged-objects")
        .await
        .into_iter()
        .filter(|row| !(row["object_type"] == "dcim.site" && row["object_id"] == 1))
        .collect();
    mock.replace_records("extras.tagged-objects", memberships)
        .await;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let cleared: Vec<String> = sqlx::query_scalar("SELECT tags FROM dcim_site WHERE id=$1")
        .bind(site_id)
        .fetch_one(pool)
        .await?;
    assert!(cleared.is_empty());
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn another_provider_cannot_adopt_global_tag_definitions() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let mock = spawn_mock_netbox().await?;
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let first = seed_provider_row(&state.db_pool).await?;
    let second = seed_provider_row(&state.db_pool).await?;
    let first_config = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        first,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let second_config = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        second,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, first, &first_config).await?;
    let first_count = binding_count(&state.db_pool, first).await?;
    let error = run_pull_direct(&state, &mock, second, &second_config)
        .await
        .expect_err("global tag must not be adopted by name");
    let findings = pull_validation_findings(&error, "inventory_preflight:target_graph_blocked");
    assert!(findings.iter().any(|finding| {
        finding.code == FindingCode::TargetDefinitionConflict
            && finding.entity.as_deref() == Some("extras.tags")
            && finding.field_path.as_deref() == Some("slug")
            && finding
                .edge
                .as_ref()
                .is_some_and(|edge| edge.target_local_id.is_some())
    }));
    assert_eq!(binding_count(&state.db_pool, second).await?, 0);
    assert_eq!(binding_count(&state.db_pool, first).await?, first_count);
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn absent_custom_fields_preserve_but_empty_or_null_clears_values() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let mock = spawn_mock_netbox().await?;
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    let id = binding_local_id(&state.db_pool, provider, "dcim.devices", "1").await?;
    let original = mock.records("dcim.devices").await;
    let mut absent = original.clone();
    absent[0]
        .as_object_mut()
        .ok_or("device missing")?
        .remove("custom_fields");
    mock.replace_records("dcim.devices", absent).await;
    run_pull_direct(&state, &mock, provider, &reference).await?;
    let preserved: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_device WHERE id=$1")
            .bind(id)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(preserved, original[0]["custom_fields"]);
    for cleared in [json!({}), Value::Null] {
        mock.replace_records("dcim.devices", original.clone()).await;
        run_pull_direct(&state, &mock, provider, &reference).await?;
        let mut records = original.clone();
        records[0]["custom_fields"] = cleared;
        mock.replace_records("dcim.devices", records).await;
        run_pull_direct(&state, &mock, provider, &reference).await?;
        let values: Value =
            sqlx::query_scalar("SELECT custom_field_data FROM dcim_device WHERE id=$1")
                .bind(id)
                .fetch_one(&state.db_pool)
                .await?;
        assert_eq!(
            values,
            json!({}),
            "explicit empty CF values must clear stale data"
        );
    }
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn source_service_null_port_mappings_blocks_without_mutation() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let mock = spawn_mock_netbox().await?;
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let provider_id = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let service_id = binding_local_id(&state.db_pool, provider_id, "ipam.services", "1").await?;
    let mut services = mock.records("ipam.services").await;
    services[0]["port_mappings"] = Value::Null;
    mock.replace_records("ipam.services", services).await;
    assert!(
        run_pull_direct(&state, &mock, provider_id, &reference)
            .await
            .is_err()
    );
    let endpoints: Vec<String> =
        sqlx::query_scalar("SELECT port_mappings FROM ipam_service WHERE id=$1")
            .bind(service_id)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        endpoints,
        vec!["tcp/443", "tcp/80"],
        "invalid input must preserve stored endpoints"
    );
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

/// Unsupported job shapes are rejected before the source is read or cached.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn pull_only_bootstrap_never_provisions_remote_resources() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let mock = spawn_mock_netbox().await?;
    let router = piping_backend::app::build_router(state);
    let cookie = login(&router).await?;
    let provider_id = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let (status, _) = request(
        &router,
        "POST",
        &format!("/api/v1/providers/{provider_id}/bootstrap"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mock.write_count(), 0);
    assert_eq!(mock.data_get_count(), 0);
    Ok(())
}

/// Unsupported job shapes are rejected before the source is read or cached.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn unsupported_job_shapes_are_rejected_before_any_source_read() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let mock = spawn_mock_netbox().await?;
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let provider_id = seed_provider_row(&state.db_pool).await?;

    let push = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Push,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let provider_target = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::Provider { provider_id },
        ConflictMode::SourceWins,
    )
    .await?;
    let field_level = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::FieldLevel,
    )
    .await?;

    for reference in [&push, &provider_target, &field_level] {
        let error = run_pull_direct(&state, &mock, provider_id, reference)
            .await
            .expect_err("an unsupported job shape must be rejected");
        assert!(
            matches!(error, AppError::Validation(_)),
            "expected a validation rejection, got {error:?}"
        );
    }

    assert_eq!(
        mock.data_get_count(),
        0,
        "an unsupported shape must be rejected before any source data read"
    );
    assert_eq!(
        mock.schema_get_count(),
        0,
        "an unsupported shape must be rejected before the schema is fetched/cached"
    );
    assert_eq!(mock.write_count(), 0);
    assert_eq!(binding_count(&state.db_pool, provider_id).await?, 0);

    Ok(())
}

/// Seed the four native resources whose custom-field scope the projection test
/// reads back. Each carries one synthetic record.
async fn seed_native_scope_records(mock: &MockNetbox) {
    for (resource, records) in [
        (
            "dcim.inventory-items",
            vec![
                json!({"id":1,"device":{"id":1},"name":"synthetic-item","label":"","part_id":"","serial":"","status":"active","description":"","discovered":false,"tags":[]}),
            ],
        ),
        (
            "ipam.prefixes",
            vec![
                json!({"id":1,"prefix":"10.0.0.0/24","status":"active","description":"","comments":"","is_pool":false,"mark_utilized":false,"tags":[]}),
            ],
        ),
        (
            "virtualization.interfaces",
            vec![
                json!({"id":1,"virtual_machine":{"id":1},"name":"synthetic-nic","description":"","enabled":true,"tags":[]}),
            ],
        ),
        (
            "virtualization.virtual-disks",
            vec![
                json!({"id":1,"virtual_machine":{"id":1},"name":"synthetic-disk","description":"","size":4096,"tags":[]}),
            ],
        ),
    ] {
        mock.replace_records(resource, records).await;
    }
}

/// Bind one custom-field definition to every imported scope and set the same
/// `owner_team_*` value on each scope's single record. Returns the scoped field
/// name.
async fn seed_native_custom_field_scopes(
    mock: &MockNetbox,
    scopes: &[(&str, &str, &str)],
) -> String {
    let field_name = format!("owner_team_{}", mock.suffix.replace('-', "_"));
    let mut definitions = mock.records("extras.custom-fields").await;
    definitions[0]["object_types"] = json!(
        scopes
            .iter()
            .map(|(_, token, _)| *token)
            .chain(["dcim.device"])
            .collect::<Vec<_>>()
    );
    mock.replace_records("extras.custom-fields", definitions)
        .await;
    for &(resource, _, _) in scopes {
        let mut records = mock.records(resource).await;
        records[0]["custom_fields"] = json!({field_name.clone(): "invented-ops"});
        mock.replace_records(resource, records).await;
    }
    field_name
}

/// Write one bound custom-field value for an entity token and apply its secret
/// intents, so the definition becomes a canonical secret binding.
async fn bind_native_cf_secret(
    state: &AppState,
    id: Uuid,
    content_type: &str,
    field_name: &str,
) -> TestResult {
    let mut incoming = serde_json::Map::new();
    incoming.insert(field_name.to_string(), json!("invented-bound-value"));
    let outcome = state
        .services
        .custom_field_values
        .write_for_entity_token(content_type, &incoming, Default::default())
        .await?;
    state
        .services
        .custom_field_values
        .apply_secret_intents(id, outcome.secret_intents)
        .await?;
    Ok(())
}

/// The expected projection of the scoped custom field for a phase: the imported
/// value, an unbound-secret null, or the mask once a canonical binding exists.
fn expected_native_cf_value(phase: usize) -> Value {
    match phase {
        0 => json!("invented-ops"),
        1 => Value::Null,
        _ => json!("****"),
    }
}

/// Pick the projection row for a list read (found by id) or a detail read.
fn native_scope_row<'a>(body: &'a Value, id: Uuid, suffix: &str) -> Result<&'a Value, TestError> {
    if suffix.is_empty() {
        let row = body["items"]
            .as_array()
            .ok_or("items missing")?
            .iter()
            .find(|row| row["id"] == id.to_string())
            .ok_or("imported row missing")?;
        Ok(row)
    } else {
        Ok(body)
    }
}

/// Read one scope's list and detail projections behind a session and without
/// one, asserting the mask contract and the service port mapping.
async fn assert_native_scope_projection(
    router: &Router,
    cookie: &str,
    id: Uuid,
    path: &str,
    phase: usize,
    field_name: &str,
) -> TestResult {
    for suffix in [String::new(), format!("/{id}")] {
        let uri = if suffix.is_empty() {
            format!("/api/v1/inventory/{path}?limit=200")
        } else {
            format!("/api/v1/inventory/{path}{suffix}")
        };
        let (status, bytes) = request(router, "GET", &uri, None, Some(cookie)).await?;
        let (unauthenticated_status, _) = request(router, "GET", &uri, None, None).await?;
        assert_eq!(
            unauthenticated_status,
            StatusCode::FORBIDDEN,
            "unauthenticated native CF read: {path}"
        );
        assert_eq!(status, StatusCode::OK, "native CF read failed: {uri}");
        let body: Value = serde_json::from_slice(&bytes)?;
        let row = native_scope_row(&body, id, &suffix)?;
        assert_eq!(
            row["custom_fields"][field_name],
            expected_native_cf_value(phase),
            "projection mismatch: {path}"
        );
        if path == "services" {
            assert_eq!(row["port_mappings"], json!(["tcp/443", "tcp/80"]));
            assert!(row.get("protocol").is_none());
            assert!(row.get("ports").is_none());
        }
    }
    Ok(())
}

/// The native read projection covers every imported custom-field scope, not
/// merely the original six editable entity kinds. Secrets stay masked on GET.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn native_custom_fields_are_visible_and_masked_across_imported_scopes() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let mock = spawn_mock_netbox().await?;
    seed_native_scope_records(&mock).await;
    let scopes = [
        ("dcim.interfaces", "dcim.interface", "interfaces"),
        (
            "dcim.inventory-items",
            "dcim.inventoryitem",
            "inventory-items",
        ),
        ("ipam.ip-addresses", "ipam.ipaddress", "ip-addresses"),
        ("ipam.prefixes", "ipam.prefix", "prefixes"),
        ("ipam.services", "ipam.service", "services"),
        (
            "virtualization.interfaces",
            "virtualization.vminterface",
            "vm-interfaces",
        ),
        (
            "virtualization.virtual-disks",
            "virtualization.virtualdisk",
            "virtual-disks",
        ),
    ];
    let field_name = seed_native_custom_field_scopes(&mock, &scopes).await;
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let provider_id = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    run_pull_direct(&state, &mock, provider_id, &reference).await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    // Unbound secret definitions return null; only canonical secret bindings
    // produce the mask. Old JSONB plaintext must never be used for either read.
    for phase in 0..3 {
        if phase == 1 {
            sqlx::query("UPDATE custom_field SET is_secret=true WHERE name=$1")
                .bind(&field_name)
                .execute(&state.db_pool)
                .await?;
        }
        for (resource, content_type, path) in scopes {
            let id = binding_local_id(&state.db_pool, provider_id, resource, "1").await?;
            if phase == 2 {
                bind_native_cf_secret(&state, id, content_type, &field_name).await?;
            }
            assert_native_scope_projection(&router, &cookie, id, path, phase, &field_name).await?;
        }
    }
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

/// A late relation failure (a reference the binding set cannot resolve) rolls
/// the whole transaction back: zero bound rows, no completed job, and a failed
/// job is persisted for the operator.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn late_relation_failure_imports_nothing() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let mock = spawn_mock_netbox().await?;
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let provider_id = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider_id,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;

    // Point the device at a site external id that no record resolves.
    let mut devices = mock.records("dcim.devices").await;
    devices[0]["site"] = json!({ "id": 999999 });
    mock.replace_records("dcim.devices", devices).await;

    let error = run_pull_direct(&state, &mock, provider_id, &reference)
        .await
        .expect_err("an unresolvable relation must fail the pull");
    let findings = pull_validation_findings(&error, "inventory_preflight:target_graph_blocked");
    assert!(findings.iter().any(|finding| {
        finding.code == FindingCode::TargetReferenceMissing
            && finding.entity.as_deref() == Some("dcim.devices")
            && finding.record_identity_sha256.as_deref() == Some(digest(b"1").as_str())
            && finding.field_path.as_deref() == Some("site")
            && finding.edge.as_ref().is_some_and(|edge| {
                edge.target_entity.as_deref() == Some("dcim.sites")
                    && edge.target_identity_sha256.as_deref() == Some(digest(b"999999").as_str())
            })
    }));

    assert_eq!(
        binding_count(&state.db_pool, provider_id).await?,
        0,
        "a late failure must leave zero bindings"
    );
    for (table, column, value) in [
        (
            "dcim_site",
            "slug",
            format!("synthetic-site-{}", mock.suffix),
        ),
        (
            "dcim_manufacturer",
            "slug",
            format!("synthetic-manufacturing-{}", mock.suffix),
        ),
        (
            "dcim_device",
            "name",
            format!("syn-device-1-{}", mock.suffix),
        ),
        ("dcim_interface", "name", format!("eth0-{}", mock.suffix)),
        ("ipam_service", "name", format!("syn-https-{}", mock.suffix)),
        (
            "virtualization_virtualmachine",
            "name",
            format!("syn-vm-1-{}", mock.suffix),
        ),
    ] {
        let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT COUNT(*) FROM ");
        query.push(table).push(" WHERE ").push(column).push(" = $1");
        let count: i64 = query
            .build_query_scalar()
            .bind(&value)
            .fetch_one(&state.db_pool)
            .await?;
        assert_eq!(
            count, 0,
            "{table} must have no row for '{value}' after a rolled-back pull"
        );
    }
    assert_eq!(
        completed_jobs(&state.db_pool, provider_id).await?,
        0,
        "no completed job may survive"
    );
    assert_eq!(
        failed_jobs(&state.db_pool, provider_id).await?,
        1,
        "the failed pull must be persisted as a failed job"
    );

    Ok(())
}

/// The target catalogue the routes serve covers every approved row entity with
/// canonical field names (`role`, not `role_id`).
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn local_inventory_catalog_exposes_all_approved_resources() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;

    let (status, bytes) = request(
        &router,
        "GET",
        "/api/v1/sync/targets/local-inventory/resources",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes)?;
    let resources = body["resources"]
        .as_array()
        .ok_or("resources must be an array")?;

    let mut advertised: Vec<String> = resources
        .iter()
        .filter_map(|resource| resource["source_entity"].as_str().map(str::to_string))
        .collect();
    advertised.sort();
    let mut expected: Vec<String> = InventoryEntity::core()
        .chain(std::iter::once(InventoryEntity::TaggedObject))
        .chain(std::iter::once(InventoryEntity::CableTermination))
        .map(|entity| entity.source_key().to_string())
        .collect();
    expected.sort();
    assert_eq!(advertised, expected);

    let device = resources
        .iter()
        .find(|resource| resource["source_entity"].as_str() == Some("dcim.devices"))
        .ok_or("dcim.devices must be advertised")?;
    let field_names: Vec<&str> = device["fields"]
        .as_array()
        .ok_or("fields must be an array")?
        .iter()
        .filter_map(|field| field["name"].as_str())
        .collect();
    assert!(field_names.contains(&"role"));
    assert!(field_names.contains(&"primary_ip4"));
    assert!(
        !field_names.contains(&"role_id"),
        "the catalogue must advertise canonical names, not physical columns"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// PIP-606: the target generation gate on the real wire
// ---------------------------------------------------------------------------
//
// The shared builder resolves the provider credential once, seals that exact
// resolution into the collected coverage, and injects the same owner into
// `LocalInventoryCatalog`, so `commit_pull` revalidates the generation it
// collected under. These tests hold the writer at the advisory lock that opens
// its target transaction: at that point collection and preparation have
// finished and no target row has been written yet, which is exactly the window
// a concurrent rotate, rebind, disable, endpoint/mode change, mapping change or
// lost occurrence must be caught in.

// The advisory lock is the writer's first target-transaction statement, so a
// backend blocked on it proves collection and preparation already completed.
async fn generation_wait_for_writer(pool: &sqlx::PgPool, blocker_pid: i32) -> TestResult {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) AND query LIKE 'SELECT pg_advisory_xact_lock%')",
            )
            .bind(blocker_pid)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

/// The complete real-wire manifest: the committed synthetic records plus every
/// resource `LocalInventoryCatalog` now requires, advertised empty. A pull must
/// cover the whole approved catalogue, so the 26-resource fixture alone is not a
/// valid source for the production adapter.
fn generation_manifest(state: &AppState, suffix: &str) -> Result<Value, TestError> {
    let mut manifest = synthetic_manifest(suffix)?;
    let resources = manifest["resources"]
        .as_object_mut()
        .ok_or("resources missing")?;
    for resource in LocalInventoryCatalog::new(state.db_pool.clone()).resources() {
        let key = resource.source_entity.as_str().to_string();
        resources.entry(key.clone()).or_insert_with(|| {
            if key == InventoryEntity::PortTemplateMapping.source_key() {
                // Derived from the front-port-template records, never fetched.
                json!({ "records": [] })
            } else {
                json!({
                    "api_path": format!("/api/{}/", key.replace('.', "/")),
                    "records": []
                })
            }
        });
    }
    Ok(manifest)
}

fn generation_site_manifest(state: &AppState, suffix: &str) -> Result<Value, TestError> {
    let mut manifest = generation_manifest(state, suffix)?;
    let resources = manifest["resources"]
        .as_object_mut()
        .ok_or("missing manifest resources")?;
    let mut site = resources
        .get(InventoryEntity::Site.source_key())
        .and_then(|resource| resource["records"].get(0))
        .cloned()
        .ok_or("missing Site fixture")?;
    for resource in resources.values_mut() {
        resource["records"] = json!([]);
    }
    site["tags"] = json!([]);
    resources
        .get_mut(InventoryEntity::Site.source_key())
        .ok_or("missing Site resource")?["records"] = json!([site]);
    Ok(manifest)
}

fn provider_chain_manifest(state: &AppState, suffix: &str) -> Result<Value, TestError> {
    let mut manifest = generation_manifest(state, suffix)?;
    let id = 900001_u64;
    let provider = json!({"id":id,"name":format!("provider-{suffix}"),"slug":format!("provider-{suffix}"),
        "description":"","comments":"","owner":null,"tags":[],"custom_fields":{},
        "accounts":[{"id":id,"account":format!("account-{suffix}"),"name":""}],"asns":[],"circuit_count":0});
    let account = json!({"id":id,"account":format!("account-{suffix}"),"name":"","provider":{"id":id},
        "description":"","comments":"","owner":null,"tags":[],"custom_fields":{}});
    let network = json!({"id":id,"name":format!("network-{suffix}"),"provider":{"id":id},"service_id":"",
        "description":"","comments":"","owner":null,"tags":[{"id":id}],"custom_fields":{}});
    for (key, record) in [
        ("circuits.providers", provider),
        ("circuits.provider-accounts", account),
        ("circuits.provider-networks", network),
    ] {
        manifest["resources"][key]["records"] = json!([record]);
    }
    let mut tag = manifest["resources"]["extras.tags"]["records"][0].clone();
    if !tag.is_object() {
        return Err("tag fixture missing".into());
    }
    tag["id"] = json!(id);
    tag["name"] = json!(format!("provider-tag-{suffix}"));
    tag["slug"] = json!(format!("provider-tag-{suffix}"));
    tag["object_types"] = json!([]);
    manifest["resources"]["extras.tags"]["records"]
        .as_array_mut()
        .ok_or("tag records missing")?
        .push(tag);
    materialize_fixture_tag_edges(&mut manifest)?;
    Ok(manifest)
}

fn cluster_scope_manifest(state: &AppState, suffix: &str) -> Result<Value, TestError> {
    let mut manifest = generation_manifest(state, suffix)?;
    manifest["resources"]["virtualization.cluster-types"]["records"] = json!([{
        "id":1,"name":format!("cluster-type-{suffix}"),"slug":format!("cluster-type-{suffix}"),"description":"","comments":"","tags":[]
    }]);
    manifest["resources"]["virtualization.clusters"]["records"] = json!([{
        "id":1,"name":format!("old-{suffix}"),"type":{"id":1},"status":{"value":"active"},
        "scope_type":"dcim.site","scope":{"id":1},"group":null,"tenant":null,"comments":"","description":"","tags":[]
    }]);
    Ok(manifest)
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis"]
async fn cluster_scope_noop_preserves_absent_creation_proof() -> TestResult {
    exercise_absent_cluster_scope(false, false).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis"]
async fn cluster_scope_derived_repair_preserves_only_intact_absent_proof() -> TestResult {
    exercise_absent_cluster_scope(true, false).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis"]
async fn cluster_scope_local_edit_is_not_blessed_by_derived_repair() -> TestResult {
    exercise_absent_cluster_scope(true, true).await
}

async fn exercise_absent_cluster_scope(repair: bool, drift: bool) -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let mut manifest = cluster_scope_manifest(&state, &suffix)?;
    manifest["resources"]["dcim.site-groups"]["records"] = json!([{
        "id":1,"name":format!("scope-group-{suffix}"),"slug":format!("scope-group-{suffix}"),"parent":null,"description":"","comments":"","tags":[]
    }]);
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let mapping = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    sqlx::query("UPDATE mapping_configurations SET absence_policy='delete_source_owned' WHERE logical_id=$1 AND version_id=$2")
        .bind(mapping.logical_id).bind(mapping.version_id).execute(&state.db_pool).await?;
    generation_pull(&state, provider, &mapping).await?;
    let cluster =
        binding_local_id(&state.db_pool, provider, "virtualization.clusters", "1").await?;
    let before:i64=sqlx::query_scalar("SELECT generation FROM sync_native_unit_lifecycle WHERE native_table='virtualization_cluster' AND native_unit_key=$1")
        .bind(cluster.to_string()).fetch_one(&state.db_pool).await?;
    mock.replace_records("virtualization.clusters", vec![])
        .await;
    if drift {
        sqlx::query("UPDATE virtualization_cluster SET comments='native local edit' WHERE id=$1")
            .bind(cluster)
            .execute(&state.db_pool)
            .await?;
    }
    if repair {
        let mut sites = mock.records("dcim.sites").await;
        sites[0]["group"] = json!({"id":1});
        mock.replace_records("dcim.sites", sites).await;
    }
    let first = generation_pull(&state, provider, &mapping).await?;
    assert_eq!(first.status, SyncStatus::Completed);
    let (generation,proof):(i64,i64)=sqlx::query_as("SELECT l.generation,o.last_applied_lifecycle_generation FROM sync_native_unit_lifecycle l JOIN sync_inventory_ownership o ON o.native_table=l.native_table AND o.native_id=$1 AND o.state='active' WHERE l.native_table='virtualization_cluster' AND l.native_unit_key=$2")
        .bind(cluster).bind(cluster.to_string()).fetch_one(&state.db_pool).await?;
    if drift {
        assert!(
            generation > proof,
            "native edits cannot be adopted by cache repair"
        );
    } else {
        assert_eq!(generation, proof);
        if repair {
            assert!(generation > before);
        } else {
            assert_eq!(generation, before, "no-op must not fire lifecycle UPDATE");
        }
    }
    let second = generation_pull(&state, provider, &mapping).await?;
    assert_eq!(second.status, SyncStatus::Completed);
    assert_eq!(second.stats["reconciliation"]["applied"], 0);
    let comments: String =
        sqlx::query_scalar("SELECT comments FROM virtualization_cluster WHERE id=$1")
            .bind(cluster)
            .fetch_one(&state.db_pool)
            .await?;
    if drift {
        assert_eq!(comments, "native local edit");
    }
    assert_eq!(
        binding_local_id(&state.db_pool, provider, "virtualization.clusters", "1").await?,
        cluster,
        "a cache repair does not turn a missing collection row into permission to delete"
    );
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis"]
async fn cluster_scope_final_site_controls_name_uniqueness_and_atomic_upsert() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let mut manifest = cluster_scope_manifest(&state, &suffix)?;
    let mut second_site = manifest["resources"]["dcim.sites"]["records"][0].clone();
    second_site["id"] = json!(2);
    second_site["name"] = json!(format!("second-site-{suffix}"));
    second_site["slug"] = json!(format!("second-site-{suffix}"));
    second_site["tags"] = json!([]);
    manifest["resources"]["dcim.sites"]["records"]
        .as_array_mut()
        .ok_or("sites missing")?
        .push(second_site);
    manifest["resources"]["dcim.locations"]["records"] = json!([{
        "id":1,"name":format!("scope-location-{suffix}"),"slug":format!("scope-location-{suffix}"),"site":{"id":1},
        "parent":null,"tenant":null,"status":{"value":"active"},"description":"","comments":"","facility":"","tags":[]
    }]);
    let mut second = manifest["resources"]["virtualization.clusters"]["records"][0].clone();
    second["id"] = json!(2);
    second["name"] = json!(format!("new-{suffix}"));
    manifest["resources"]["virtualization.clusters"]["records"]
        .as_array_mut()
        .ok_or("clusters missing")?
        .push(second);
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let mapping = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    generation_pull(&state, provider, &mapping).await?;
    let cluster =
        binding_local_id(&state.db_pool, provider, "virtualization.clusters", "1").await?;
    let site_b = binding_local_id(&state.db_pool, provider, "dcim.sites", "2").await?;
    let mut clusters = mock.records("virtualization.clusters").await;
    clusters[0]["name"] = json!(format!("new-{suffix}"));
    clusters[0]["scope"] = json!({"id":2});
    mock.replace_records("virtualization.clusters", clusters.clone())
        .await;
    assert_eq!(
        generation_pull(&state, provider, &mapping).await?.status,
        SyncStatus::Completed
    );
    let actual: Uuid =
        sqlx::query_scalar("SELECT _site_id FROM virtualization_cluster WHERE id=$1")
            .bind(cluster)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(actual, site_b);
    clusters[0]["name"] = json!(format!("old-{suffix}"));
    clusters[0]["scope_type"] = json!("dcim.location");
    clusters[0]["scope"] = json!({"id":1});
    mock.replace_records("virtualization.clusters", clusters.clone())
        .await;
    generation_pull(&state, provider, &mapping).await?;
    let mut locations = mock.records("dcim.locations").await;
    locations[0]["site"] = json!({"id":2});
    mock.replace_records("dcim.locations", locations).await;
    clusters[0]["name"] = json!(format!("new-{suffix}"));
    mock.replace_records("virtualization.clusters", clusters)
        .await;
    assert_eq!(
        generation_pull(&state, provider, &mapping).await?.status,
        SyncStatus::Completed
    );
    let actual: Uuid =
        sqlx::query_scalar("SELECT _site_id FROM virtualization_cluster WHERE id=$1")
            .bind(cluster)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(actual, site_b);
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

fn materialize_fixture_tag_edges(manifest: &mut Value) -> Result<(), TestError> {
    let mut tagged = Vec::new();
    for (key, resource) in manifest["resources"]
        .as_object()
        .ok_or("resources missing")?
    {
        let Some(entity) = InventoryEntity::from_source_key(key).filter(|entity| entity.has_tags())
        else {
            continue;
        };
        let Some((app, model)) = entity.content_type() else {
            continue;
        };
        for record in resource["records"].as_array().ok_or("records missing")? {
            for tag in record["tags"].as_array().into_iter().flatten() {
                tagged.push(json!({"id":900001+tagged.len(),"tag":tag,"object_type":format!("{app}.{model}"),
                    "object_id":record["id"],"object":{"id":record["id"]}}));
            }
        }
    }
    manifest["resources"]["extras.tagged-objects"]["records"] = Value::Array(tagged);
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis"]
async fn provider_chain_import_preserves_native_memberships() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = provider_chain_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let source = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    invalidate_mock_schema(&state, &mock).await?;
    let mapping = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        source,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    assert_eq!(
        generation_pull(&state, source, &mapping).await?.status,
        SyncStatus::Completed
    );
    let bindings: Vec<(String,Uuid)> = sqlx::query_as(
        "SELECT source_entity,local_id FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity IN ('circuits.providers','circuits.provider-accounts','circuits.provider-networks')",
    ).bind(source).fetch_all(&state.db_pool).await?;
    let bindings: BTreeMap<_, _> = bindings.into_iter().collect();
    assert_eq!(bindings.len(), 3);
    let provider = bindings["circuits.providers"];
    let account = bindings["circuits.provider-accounts"];
    let network = bindings["circuits.provider-networks"];
    let linked: bool = sqlx::query_scalar("SELECT (SELECT provider_id=$1 FROM circuits_provideraccount WHERE id=$2) AND (SELECT provider_id=$1 FROM circuits_providernetwork WHERE id=$3)")
        .bind(provider).bind(account).bind(network).fetch_one(&state.db_pool).await?;
    assert!(linked);
    let proved: i64 = sqlx::query_scalar("SELECT count(*) FROM sync_inventory_ownership WHERE source_provider_id=$1 AND unit_kind='record' AND state='active' AND native_table IN ('circuits_provider','circuits_provideraccount','circuits_providernetwork')")
        .bind(source).fetch_one(&state.db_pool).await?;
    assert_eq!(proved, 3);
    let tag: Uuid = sqlx::query_scalar("SELECT local_id FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity='extras.tags' AND external_id='900001'")
        .bind(source).fetch_one(&state.db_pool).await?;
    let local_tag = Uuid::now_v7();
    sqlx::query("INSERT INTO inventory_tag (id,name,slug) VALUES ($1,$2,$2)")
        .bind(local_tag)
        .bind(format!("local-provider-tag-{suffix}"))
        .execute(&state.db_pool)
        .await?;
    sqlx::query("UPDATE circuits_providernetwork SET tags=array_append(tags,$2) WHERE id=$1")
        .bind(network)
        .bind(local_tag.to_string())
        .execute(&state.db_pool)
        .await?;
    assert_eq!(
        generation_pull(&state, source, &mapping).await?.status,
        SyncStatus::Completed
    );
    let tags: Vec<String> =
        sqlx::query_scalar("SELECT tags FROM circuits_providernetwork WHERE id=$1")
            .bind(network)
            .fetch_one(&state.db_pool)
            .await?;
    assert!(tags.contains(&tag.to_string()) && tags.contains(&local_tag.to_string()));
    let mut invalid = manifest["resources"]["circuits.providers"]["records"][0].clone();
    invalid["accounts"] = json!([]);
    mock.replace_records("circuits.providers", vec![invalid])
        .await;
    assert!(generation_pull(&state, source, &mapping).await.is_err());
    let after: Vec<String> =
        sqlx::query_scalar("SELECT tags FROM circuits_providernetwork WHERE id=$1")
            .bind(network)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(after, tags);
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

/// The provider import joins the shared commit hook: its core row is admitted to
/// the canonical object decision, so a caller without Provider Create stores
/// nothing, an independent Create grant admits the row and its binding, a class
/// UPDATE deny keeps the stored row untouched, and a populated `asns` relation is
/// a `FieldUnsupported` validation blocker rather than a policy refusal.
#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis"]
async fn provider_import_admission_requires_object_create_authority() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = provider_chain_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    // The sync provider record carries the runner's base URL; the inventory
    // provider row the import writes is a different, imported object.
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    invalidate_mock_schema(&state, &mock).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let source_name = format!("provider-{suffix}");

    // Every other object may be created: only `circuits.provider` is refused, so
    // nothing but the provider decision can explain the refusal.
    let (_, role, context) = restricted_import_context(&state, &broad_import_grants()).await?;
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "circuits.provider"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let baseline = generation_identity(&state.db_pool, provider).await?;
    let error = generation_pull_as(&state, provider, &reference, context.clone())
        .await
        .expect_err("a provider create without Create authority must refuse");
    assert!(matches!(&error, AppError::Forbidden(_)), "{error:?}");
    assert_eq!(
        provider_rows_named(&state.db_pool, &source_name).await?,
        0,
        "no provider row is written"
    );
    assert_eq!(
        binding_count(&state.db_pool, provider).await?,
        0,
        "no binding is written"
    );
    assert_eq!(
        generation_identity(&state.db_pool, provider).await?,
        baseline,
        "a refused import leaves the baseline identities untouched"
    );

    // The independent Create grant admits the row through the same runner.
    sqlx::query(
        "DELETE FROM rbac_policy WHERE subjects @> $1 AND actions @> '[\"CREATE\"]'::jsonb \
         AND effect = 'deny'",
    )
    .bind(json!([format!("role:{role}")]))
    .execute(&state.db_pool)
    .await?;
    bump_import_policy_cache().await?;
    let job = generation_pull_as(&state, provider, &reference, context.clone()).await?;
    assert_eq!(job.status, SyncStatus::Completed);
    let provider_local =
        binding_local_id(&state.db_pool, provider, "circuits.providers", "900001").await?;
    assert_eq!(
        provider_rows_named(&state.db_pool, &source_name).await?,
        1,
        "the admitted import stores the provider row"
    );
    let chain_bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_binding WHERE domain_id=$1 \
         AND source_entity IN ('circuits.providers','circuits.provider-accounts','circuits.provider-networks')",
    )
    .bind(provider)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(
        chain_bindings, 3,
        "the provider chain binds its canonical rows"
    );

    // A class UPDATE deny refuses the update and keeps the stored row.
    let stored: (String, String, Vec<String>) =
        sqlx::query_as("SELECT name, comments, tags FROM circuits_provider WHERE id=$1")
            .bind(provider_local)
            .fetch_one(&state.db_pool)
            .await?;
    let mut providers = mock.records("circuits.providers").await;
    providers[0]["name"] = json!(format!("provider-renamed-{suffix}"));
    providers[0]["comments"] = json!("imported comment");
    mock.replace_records("circuits.providers", providers).await;
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "circuits.provider"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let error = generation_pull_as(&state, provider, &reference, context.clone())
        .await
        .expect_err("a provider update deny must refuse the pull");
    assert!(matches!(&error, AppError::Forbidden(_)), "{error:?}");
    let after: (String, String, Vec<String>) =
        sqlx::query_as("SELECT name, comments, tags FROM circuits_provider WHERE id=$1")
            .bind(provider_local)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        after, stored,
        "a denied update keeps the name, comments and tags"
    );

    // A populated `asns` relation is a mapping blocker, not a policy decision, and
    // it mutates nothing.
    sqlx::query(
        "DELETE FROM rbac_policy WHERE subjects @> $1 AND actions @> '[\"UPDATE\"]'::jsonb \
         AND effect = 'deny'",
    )
    .bind(json!([format!("role:{role}")]))
    .execute(&state.db_pool)
    .await?;
    bump_import_policy_cache().await?;
    let mut populated = mock.records("circuits.providers").await;
    populated[0]["asns"] = json!([{"id": 64512}]);
    mock.replace_records("circuits.providers", populated).await;
    let error = generation_pull_as(&state, provider, &reference, context.clone())
        .await
        .expect_err("a populated asns relation must block the import");
    let findings = pull_validation_findings(&error, "inventory_preflight:preparation_blocked");
    assert!(
        findings
            .iter()
            .any(|finding| finding.code == FindingCode::FieldUnsupported
                && finding.entity.as_deref() == Some("circuits.providers")
                && finding.field_path.as_deref() == Some("asns")),
        "the populated asns relation is reported as an unsupported field: {findings:?}"
    );
    let after: (String, String, Vec<String>) =
        sqlx::query_as("SELECT name, comments, tags FROM circuits_provider WHERE id=$1")
            .bind(provider_local)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(after, stored, "a blocked import mutates nothing");
    assert_eq!(mock.write_count(), 0);

    Ok(())
}

/// The provider-network import joins the shared commit hook: its core row is a
/// canonical object decision, so a caller without Network Create stores no
/// network row or binding while the provider-chain prerequisite baseline stays
/// untouched, an independent Create grant admits the row on its bound provider, a
/// class UPDATE deny keeps the stored name, `service_id`, provider FK and tags,
/// and an object-scoped UPDATE allow then applies the source change.
#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis"]
async fn provider_network_import_admission_requires_object_create_authority() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = provider_chain_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    // The sync provider record carries the runner's base URL; the inventory
    // provider/network rows the import writes are different, imported objects.
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    invalidate_mock_schema(&state, &mock).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let network_name = format!("network-{suffix}");

    // Every other object may be created: only `circuits.providernetwork` is
    // refused, so nothing but the network decision can explain the refusal.
    let (_, role, context) = restricted_import_context(&state, &broad_import_grants()).await?;
    let network_create_deny = insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "circuits.providernetwork"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let baseline = generation_identity(&state.db_pool, provider).await?;
    let error = generation_pull_as(&state, provider, &reference, context.clone())
        .await
        .expect_err("a network create without Create authority must refuse");
    assert!(matches!(&error, AppError::Forbidden(_)), "{error:?}");
    assert_eq!(
        network_rows_named(&state.db_pool, &network_name).await?,
        0,
        "no provider-network row is written"
    );
    assert_eq!(
        network_binding_count(&state.db_pool, provider).await?,
        0,
        "no provider-network binding is written"
    );
    assert_eq!(
        generation_identity(&state.db_pool, provider).await?,
        baseline,
        "a refused network import leaves the provider-chain prerequisite baseline untouched"
    );

    // Removing only the network deny admits the whole chain through the same
    // canonical runner, on the provider row its own binding produced.
    sqlx::query("DELETE FROM rbac_policy WHERE id = $1")
        .bind(network_create_deny)
        .execute(&state.db_pool)
        .await?;
    bump_import_policy_cache().await?;
    let job = generation_pull_as(&state, provider, &reference, context.clone()).await?;
    assert_eq!(job.status, SyncStatus::Completed);
    let network = binding_local_id(
        &state.db_pool,
        provider,
        "circuits.provider-networks",
        "900001",
    )
    .await?;
    let provider_local =
        binding_local_id(&state.db_pool, provider, "circuits.providers", "900001").await?;
    let linked: bool =
        sqlx::query_scalar("SELECT provider_id = $2 FROM circuits_providernetwork WHERE id = $1")
            .bind(network)
            .bind(provider_local)
            .fetch_one(&state.db_pool)
            .await?;
    assert!(linked, "the imported network references its bound provider");

    // A local tag owned by this installation, plus the importer's own tag, must
    // both survive a refused update.
    let local_tag = Uuid::now_v7();
    sqlx::query("INSERT INTO inventory_tag (id,name,slug) VALUES ($1,$2,$2)")
        .bind(local_tag)
        .bind(format!("pn-local-tag-{suffix}"))
        .execute(&state.db_pool)
        .await?;
    sqlx::query("UPDATE circuits_providernetwork SET tags = array_append(tags, $2) WHERE id = $1")
        .bind(network)
        .bind(local_tag.to_string())
        .execute(&state.db_pool)
        .await?;
    let before = network_identity(&state.db_pool, network).await?;

    let network_update_deny = insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "circuits.providernetwork"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let mut networks = mock.records("circuits.provider-networks").await;
    networks[0]["name"] = json!(format!("network-renamed-{suffix}"));
    networks[0]["service_id"] = json!("svc-imported");
    mock.replace_records("circuits.provider-networks", networks)
        .await;
    let error = generation_pull_as(&state, provider, &reference, context.clone())
        .await
        .expect_err("a network update deny must refuse the pull");
    assert!(matches!(&error, AppError::Forbidden(_)), "{error:?}");
    let after = network_identity(&state.db_pool, network).await?;
    assert_eq!(
        after, before,
        "a denied update keeps the name, service_id, provider FK and tags"
    );

    // The narrow allow replaces the class deny with the exact object grant.
    sqlx::query("DELETE FROM rbac_policy WHERE id = $1")
        .bind(network_update_deny)
        .execute(&state.db_pool)
        .await?;
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{network}")]),
        None,
    )
    .await?;
    bump_import_policy_cache().await?;
    let job = generation_pull_as(&state, provider, &reference, context.clone()).await?;
    assert_eq!(job.status, SyncStatus::Completed);
    let renamed = network_identity(&state.db_pool, network).await?;
    assert_eq!(renamed.0, format!("network-renamed-{suffix}"));
    assert_eq!(renamed.1, "svc-imported");
    assert_eq!(renamed.2, provider_local, "the provider FK is stable");
    assert!(
        renamed.3.contains(&local_tag.to_string()),
        "the installation's own tag is conserved: {renamed:?}"
    );
    assert_eq!(mock.write_count(), 0);

    Ok(())
}

/// The provider row count the import would have created under the fixture name.
async fn provider_rows_named(pool: &sqlx::PgPool, name: &str) -> Result<i64, TestError> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM circuits_provider WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

/// The provider-network row count under the fixture name.
async fn network_rows_named(pool: &sqlx::PgPool, name: &str) -> Result<i64, TestError> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM circuits_providernetwork WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

/// The imported provider-network bindings of one provider.
async fn network_binding_count(pool: &sqlx::PgPool, provider: Uuid) -> Result<i64, TestError> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_binding \
         WHERE domain_id = $1 AND source_entity = 'circuits.provider-networks'",
    )
    .bind(provider)
    .fetch_one(pool)
    .await?)
}

/// The payload-owned provider-network columns a refused or applied update must
/// leave exactly as stored.
async fn network_identity(
    pool: &sqlx::PgPool,
    id: Uuid,
) -> Result<(String, String, Uuid, Vec<String>), TestError> {
    Ok(sqlx::query_as(
        "SELECT name, service_id, provider_id, tags FROM circuits_providernetwork WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?)
}

/// The provider-account row count the import would have created under the
/// fixture account.
async fn provider_account_rows_named(pool: &sqlx::PgPool, account: &str) -> Result<i64, TestError> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM circuits_provideraccount WHERE account = $1")
            .bind(account)
            .fetch_one(pool)
            .await?,
    )
}

/// The imported provider-account bindings of one provider.
async fn provider_account_binding_count(
    pool: &sqlx::PgPool,
    provider: Uuid,
) -> Result<i64, TestError> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_binding \
         WHERE domain_id = $1 AND source_entity = 'circuits.provider-accounts'",
    )
    .bind(provider)
    .fetch_one(pool)
    .await?)
}

/// The payload-owned provider-account columns a refused or applied update must
/// leave exactly as stored.
async fn provider_account_identity(
    pool: &sqlx::PgPool,
    id: Uuid,
) -> Result<(String, String, Uuid, Vec<String>), TestError> {
    Ok(sqlx::query_as(
        "SELECT account, name, provider_id, tags FROM circuits_provideraccount WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis"]
async fn provider_account_import_admission_requires_object_authority() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = provider_chain_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    invalidate_mock_schema(&state, &mock).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let account_name = format!("account-{suffix}");

    // Every other object may be created: only `circuits.provideraccount` is
    // refused, so nothing but the account decision can explain the refusal.
    let (_, role, context) = restricted_import_context(&state, &broad_import_grants()).await?;
    let account_create_deny = insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "circuits.provideraccount"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let baseline = generation_identity(&state.db_pool, provider).await?;
    let error = generation_pull_as(&state, provider, &reference, context.clone())
        .await
        .expect_err("an account create without Create authority must refuse");
    assert!(matches!(&error, AppError::Forbidden(_)), "{error:?}");
    assert_eq!(
        provider_account_rows_named(&state.db_pool, &account_name).await?,
        0,
        "no provider-account row is written"
    );
    assert_eq!(
        provider_account_binding_count(&state.db_pool, provider).await?,
        0,
        "no provider-account binding is written"
    );
    assert_eq!(
        generation_identity(&state.db_pool, provider).await?,
        baseline,
        "a refused account import leaves the provider-chain prerequisite baseline untouched"
    );

    // Removing only the account deny admits the whole chain through the same
    // canonical runner, on the provider row its own binding produced. The
    // account's `provider` reference is an independent grant, never the sync
    // provider identity and never a natural-key adoption.
    sqlx::query("DELETE FROM rbac_policy WHERE id = $1")
        .bind(account_create_deny)
        .execute(&state.db_pool)
        .await?;
    bump_import_policy_cache().await?;
    let job = generation_pull_as(&state, provider, &reference, context.clone()).await?;
    assert_eq!(job.status, SyncStatus::Completed);
    let account = binding_local_id(
        &state.db_pool,
        provider,
        "circuits.provider-accounts",
        "900001",
    )
    .await?;
    let provider_local =
        binding_local_id(&state.db_pool, provider, "circuits.providers", "900001").await?;
    let linked: bool =
        sqlx::query_scalar("SELECT provider_id = $2 FROM circuits_provideraccount WHERE id = $1")
            .bind(account)
            .bind(provider_local)
            .fetch_one(&state.db_pool)
            .await?;
    assert!(linked, "the imported account references its bound provider");

    // A local tag owned by this installation, plus the importer's own tag, must
    // both survive a refused update.
    let local_tag = Uuid::now_v7();
    sqlx::query("INSERT INTO inventory_tag (id,name,slug) VALUES ($1,$2,$2)")
        .bind(local_tag)
        .bind(format!("pa-local-tag-{suffix}"))
        .execute(&state.db_pool)
        .await?;
    sqlx::query("UPDATE circuits_provideraccount SET tags = array_append(tags, $2) WHERE id = $1")
        .bind(account)
        .bind(local_tag.to_string())
        .execute(&state.db_pool)
        .await?;
    let before = provider_account_identity(&state.db_pool, account).await?;

    let account_update_deny = insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "circuits.provideraccount"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let mut accounts = mock.records("circuits.provider-accounts").await;
    accounts[0]["account"] = json!(format!("account-renamed-{suffix}"));
    accounts[0]["name"] = json!("renamed name");
    mock.replace_records("circuits.provider-accounts", accounts)
        .await;
    let error = generation_pull_as(&state, provider, &reference, context.clone())
        .await
        .expect_err("an account update deny must refuse the pull");
    assert!(matches!(&error, AppError::Forbidden(_)), "{error:?}");
    let after = provider_account_identity(&state.db_pool, account).await?;
    assert_eq!(
        after, before,
        "a denied update keeps the account, name, provider FK and tags"
    );

    // The narrow allow replaces the class deny with the exact object grant.
    sqlx::query("DELETE FROM rbac_policy WHERE id = $1")
        .bind(account_update_deny)
        .execute(&state.db_pool)
        .await?;
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{account}")]),
        None,
    )
    .await?;
    bump_import_policy_cache().await?;
    let job = generation_pull_as(&state, provider, &reference, context.clone()).await?;
    assert_eq!(job.status, SyncStatus::Completed);
    let renamed = provider_account_identity(&state.db_pool, account).await?;
    assert_eq!(renamed.0, format!("account-renamed-{suffix}"));
    assert_eq!(renamed.1, "renamed name");
    assert_eq!(renamed.2, provider_local, "the provider FK is stable");
    assert!(
        renamed.3.contains(&local_tag.to_string()),
        "the installation's own tag is conserved: {renamed:?}"
    );
    assert_eq!(mock.write_count(), 0);

    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis"]
async fn selector_retain_preserves_unselected_and_native_members() -> TestResult {
    exercise_selector_retention(false).await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis"]
async fn selector_delete_policy_retains_unproven_members_and_flow_endpoints() -> TestResult {
    exercise_selector_retention(true).await
}

async fn exercise_selector_retention(delete_source_owned: bool) -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let mut manifest = generation_manifest(&state, &suffix)?;
    let random = Uuid::now_v7().as_u128();
    let mut second_ip = manifest["resources"]["ipam.ip-addresses"]["records"][0].clone();
    second_ip["id"] = json!(2);
    second_ip["address"] = json!(format!(
        "2001:db8:{:x}:{:x}:{:x}:{:x}:1:2/128",
        (random >> 48) & 0xffff,
        (random >> 32) & 0xffff,
        (random >> 16) & 0xffff,
        random & 0xffff
    ));
    second_ip["assigned_object_type"] = Value::Null;
    second_ip["assigned_object"] = Value::Null;
    manifest["resources"]["ipam.ip-addresses"]["records"]
        .as_array_mut()
        .ok_or("IP records missing")?
        .push(second_ip);
    for collection in [
        "application-roles",
        "applications",
        "dataflow-groups",
        "dataflows",
        "objectalias",
    ] {
        manifest["resources"][format!("data-flows.{collection}")] = json!({"records":[]});
    }
    let mut alias = json!({
        "id":7,"url":"http://localhost/alias/7/","display":"selector alias","name":format!("selector-alias-{suffix}"),
        "description":"","comments":"","owner":null,"tags":[],"prefixes":[],"ip_ranges":[],
        "ip_addresses":[{"id":1},{"id":2}],"device_tags":[],"virtual_machine_tags":[],
        "tag_matching_rule":{"value":"primary","label":"Primary IPs"}
    });
    manifest["resources"]["data-flows.objectalias"]["records"] = Value::Array(vec![alias.clone()]);
    manifest["resources"]["data-flows.dataflows"]["records"] = json!([{
        "id":9,"url":"http://localhost/flow/9/","display":"selector flow","name":format!("selector-flow-{suffix}"),
        "description":"","comments":"","application":null,"group":null,"tenant":null,"owner":null,
        "status":{"value":"enabled","label":"Enabled"},"inherited_status":{"value":"enabled","label":"Enabled"},
        "protocol":{"value":"tcp","label":"TCP"},"source_ports":[],"destination_ports":[],
        "sources":[{"id":7,"url":"http://localhost/alias/7/","display":"selector alias","name":"selector alias","description":""}],
        "destinations":[],"tags":[],"inherited_tags":[],"custom_fields":{},"created":null,"last_updated":null
    }]);
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    set_plugin_schema(&mock, true);
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    invalidate_mock_schema(&state, &mock).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    if delete_source_owned {
        sqlx::query("UPDATE mapping_configurations SET absence_policy='delete_source_owned' WHERE logical_id=$1 AND version_id=$2")
            .bind(reference.logical_id).bind(reference.version_id).execute(&state.db_pool).await?;
    }
    assert_eq!(
        generation_pull(&state, provider, &reference).await?.status,
        SyncStatus::Completed
    );
    let group = binding_local_id(&state.db_pool, provider, "data-flows.objectalias", "7").await?;
    let flow = binding_local_id(&state.db_pool, provider, "data-flows.dataflows", "9").await?;
    let native = state
        .repositories
        .dataflows
        .get(flow)
        .await?
        .ok_or("flow missing")?;
    assert_eq!(native.sources.len(), 1);
    assert!(native.destinations.is_empty());
    assert_eq!(native.sources[0].object_id, Some(group));
    let ip = binding_local_id(&state.db_pool, provider, "ipam.ip-addresses", "2").await?;
    let owned: (Uuid, i16) = sqlx::query_as(
        "SELECT id,position FROM inventory_dataflow_selector WHERE group_id=$1 AND ipaddress_id=$2",
    )
    .bind(group)
    .bind(ip)
    .fetch_one(&state.db_pool)
    .await?;
    let proof: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sync_inventory_ownership WHERE source_provider_id=$1 AND unit_kind='selector_row' AND native_id=$2 AND state='active')")
        .bind(provider).bind(owned.0).fetch_one(&state.db_pool).await?;
    assert!(proof, "actual inserted UUID must have creation provenance");
    let local = Uuid::now_v7();
    sqlx::query("INSERT INTO inventory_dataflow_selector (id,group_id,side,position,object_type,ipaddress_id) VALUES ($1,$2,'member',9,'ipam.ipaddress',$3)")
        .bind(local).bind(group).bind(ip).execute(&state.db_pool).await?;
    let flow_source: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_dataflow_selector WHERE dataflow_id=$1 AND side='source' AND addressgroup_id=$2",
    )
    .bind(flow)
    .bind(group)
    .fetch_one(&state.db_pool)
    .await?;
    sqlx::query("UPDATE inventory_dataflow_selector SET position=6 WHERE id=$1")
        .bind(owned.0)
        .execute(&state.db_pool)
        .await?;
    let ids = vec![owned.0, local, flow_source];
    let before: Vec<(Uuid, i16)> = sqlx::query_as(
        "SELECT id,position FROM inventory_dataflow_selector WHERE id=ANY($1) ORDER BY id",
    )
    .bind(&ids)
    .fetch_all(&state.db_pool)
    .await?;
    assert_eq!(before.len(), 3);

    // The provider can hide members or endpoints without changing the list shape.
    alias["ip_addresses"] = json!([{"id":1}]);
    mock.replace_records("data-flows.objectalias", vec![alias])
        .await;
    let mut flows = mock.records("data-flows.dataflows").await;
    flows[0]["sources"] = json!([]);
    mock.replace_records("data-flows.dataflows", flows).await;
    for _ in 0..2 {
        assert_eq!(
            generation_pull(&state, provider, &reference).await?.status,
            SyncStatus::Completed
        );
    }
    let observations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_absence WHERE provider_id=$1 AND unit_kind='selector_row' AND native_id=ANY($2)",
    )
    .bind(provider)
    .bind(&ids)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(
        observations, 0,
        "valid-looking lists do not prove selector absence"
    );

    let mut ips = mock.records("ipam.ip-addresses").await;
    ips.retain(|record| record["id"] != json!(2));
    mock.replace_records("ipam.ip-addresses", ips).await;
    for _ in 0..2 {
        assert_eq!(
            generation_pull(&state, provider, &reference).await?.status,
            SyncStatus::Completed
        );
    }
    let retained: Vec<(Uuid, i16)> = sqlx::query_as(
        "SELECT id,position FROM inventory_dataflow_selector WHERE id=ANY($1) ORDER BY id",
    )
    .bind(&ids)
    .fetch_all(&state.db_pool)
    .await?;
    assert_eq!(
        retained, before,
        "source-owned and local selectors are unchanged"
    );
    let endpoint_retained: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ipam_ipaddress WHERE id=$1)")
            .bind(ip)
            .fetch_one(&state.db_pool)
            .await?;
    assert!(
        endpoint_retained,
        "an unobserved endpoint is not a deletion"
    );
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

fn set_plugin_schema(mock: &MockNetbox, present: bool) {
    let mut schema = mock.state.schema.write().expect("mock schema lock");
    for (collection, component) in [
        ("application-roles", "ApplicationRole"),
        ("applications", "Application"),
        ("dataflow-groups", "DataFlowGroup"),
        ("dataflows", "DataFlow"),
        ("objectalias", "ObjectAlias"),
    ] {
        let list = format!("/api/plugins/data-flows/{collection}/");
        let detail = format!("{list}{{id}}/");
        let paths = schema["paths"].as_object_mut().expect("schema paths");
        paths.remove(&list);
        paths.remove(&detail);
        if present {
            let operation = collection.replace('-', "_");
            paths.insert(
                list,
                json!({"get":{"operationId":format!("plugins_data_flows_{operation}_list")}}),
            );
            paths.insert(detail, json!({"get":{"operationId":format!("plugins_data_flows_{operation}_retrieve"),"responses":{"200":{"content":{"application/json":{"schema":{"$ref":format!("#/components/schemas/{component}")}}}}}}}));
            schema["components"]["schemas"][component] =
                json!({"type":"object","properties":dataflow_schema::serializer(collection)});
        }
    }
}

async fn invalidate_mock_schema(state: &AppState, mock: &MockNetbox) -> Result<(), TestError> {
    let mut config = piping_inventory_domain::config::NetboxConfig::default();
    config.base_url = mock.base_url.clone();
    piping_backend::integrations::netbox::NetboxSchemaProvider::new_with_cache(
        config,
        Arc::new(Mutex::new(state.redis.clone())),
    )
    .invalidate_cache()
    .await?;
    Ok(())
}

async fn generation_request(state: &AppState) -> Result<RequestContext, TestError> {
    let user: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
        .bind(TEST_ADMIN_USERNAME)
        .fetch_one(&state.db_pool)
        .await?;
    Ok(RequestContext::new(
        Some(user),
        "session".to_string(),
        None,
        Uuid::now_v7().to_string(),
        RequestAuth::default(),
    ))
}

/// The stable identity of every binding and ownership proof, with the observation
/// stamps a later pull legitimately advances excluded by construction.
async fn generation_identity(pool: &sqlx::PgPool, provider: Uuid) -> Result<Value, TestError> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_build_object(\
         'bindings', COALESCE((SELECT jsonb_agg(jsonb_build_array(source_entity, external_id, local_id) ORDER BY source_entity, external_id) FROM sync_inventory_binding WHERE domain_id=$1), '[]'::jsonb), \
         'proofs', COALESCE((SELECT jsonb_agg(jsonb_build_array(unit_kind, native_table, native_id, member_id, member_token, state, last_applied_digest) ORDER BY native_table, native_id, member_id, member_token) FROM sync_inventory_ownership WHERE source_provider_id=$1), '[]'::jsonb), \
         'absences', COALESCE((SELECT count(*) FROM sync_inventory_absence WHERE provider_id=$1), 0))",
    )
    .bind(provider)
    .fetch_one(pool)
    .await?)
}

/// Every native fact a refused commit must leave exactly as it found it.
async fn generation_state(
    pool: &sqlx::PgPool,
    provider: Uuid,
    suffix: &str,
) -> Result<Value, TestError> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_build_object(\
         'bindings', COALESCE((SELECT jsonb_agg(to_jsonb(b) ORDER BY to_jsonb(b)::text) FROM sync_inventory_binding b WHERE domain_id=$1), '[]'::jsonb), \
         'proofs', COALESCE((SELECT jsonb_agg(to_jsonb(o) ORDER BY to_jsonb(o)::text) FROM sync_inventory_ownership o WHERE source_provider_id=$1), '[]'::jsonb), \
         'absence', COALESCE((SELECT jsonb_agg(to_jsonb(a) ORDER BY to_jsonb(a)::text) FROM sync_inventory_absence a WHERE provider_id=$1), '[]'::jsonb), \
         'sites', COALESCE((SELECT jsonb_agg(to_jsonb(s) ORDER BY s.id) FROM dcim_site s WHERE name LIKE $2), '[]'::jsonb))",
    )
    .bind(provider)
    .bind(format!("%{suffix}%"))
    .fetch_one(pool)
    .await?)
}

async fn generation_intent(
    pool: &sqlx::PgPool,
    provider: Uuid,
    intent: SecretFieldIntent,
    value: Option<&str>,
) -> TestResult {
    let service = SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(pool.clone())));
    service
        .apply_intent(ApplySecretFieldIntentInput {
            consumer_type: SYNC_PROVIDER_CONSUMER_TYPE.into(),
            consumer_id: provider,
            owner_scope_type: SYNC_PROVIDER_OWNER_SCOPE_TYPE.into(),
            owner_scope_id: provider,
            field_key: SYNC_PROVIDER_FIELD_KEY_API_TOKEN.into(),
            intent,
            value: value.map(str::to_string),
            secret_id: None,
        })
        .await?;
    Ok(())
}

/// One unchanged pull through the production builder and target.
async fn generation_pull(
    state: &AppState,
    provider: Uuid,
    reference: &MappingRef,
) -> Result<SyncJob, TestError> {
    let source = state
        .repositories
        .sync_providers
        .get_by_id(provider)
        .await?
        .ok_or("provider row missing")?;
    let runner = build_inventory_pull_runner(state, &source).await?;
    let request = generation_request(state).await?;
    Ok(runner
        .run_pull(provider, &reference.to_wire(), request)
        .await?)
}

/// The same canonical runner, driven by one request's own principal.
///
/// The service-level fixture keeps the optional `data-flows` capability the
/// runner resolves from the provider registry; a hand-built source would report
/// the namespace absent and traverse no data-flow record at all.
async fn generation_pull_as(
    state: &AppState,
    provider: Uuid,
    reference: &MappingRef,
    request: RequestContext,
) -> Result<SyncJob, AppError> {
    let source = state
        .repositories
        .sync_providers
        .get_by_id(provider)
        .await?
        .ok_or_else(|| AppError::NotFound("provider row missing".into()))?;
    let runner = build_inventory_pull_runner(state, &source).await?;
    runner
        .run_pull(provider, &reference.to_wire(), request)
        .await
}

#[tokio::test]
#[ignore = "requires owned PostgreSQL and Redis; source is a loopback mock"]
async fn objectalias_withdrawal_and_return_preserve_unproven_members() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let mut manifest = generation_manifest(&state, &suffix)?;
    for collection in [
        "application-roles",
        "applications",
        "dataflow-groups",
        "dataflows",
        "objectalias",
    ] {
        manifest["resources"][format!("data-flows.{collection}")] = json!({"records":[]});
    }
    manifest["resources"]["data-flows.objectalias"]["records"] = json!([{
        "id":7,"url":"http://localhost/alias/7/","display":"Tagged alias","name":format!("tagged-alias-{suffix}"),
        "description":"","comments":"","owner":null,"tags":[{"id":1}],"prefixes":[],"ip_ranges":[],"ip_addresses":[{"id":1}],
        "device_tags":[],"virtual_machine_tags":[],"tag_matching_rule":{"value":"primary","label":"Primary IPs"}
    }]);
    materialize_fixture_tag_edges(&mut manifest)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    set_plugin_schema(&mock, true);
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    invalidate_mock_schema(&state, &mock).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    sqlx::query("UPDATE mapping_configurations SET absence_policy='delete_source_owned' WHERE logical_id=$1 AND version_id=$2")
        .bind(reference.logical_id).bind(reference.version_id).execute(&state.db_pool).await?;
    let first = generation_pull(&state, provider, &reference).await?;
    assert_eq!(first.stats["source_capability"], json!("present"));
    assert_eq!(
        first.stats["origin"]["kind"],
        json!("live_traversal"),
        "a live pull persists the collector's own traversal receipt: {}",
        first.stats
    );
    assert_eq!(
        first.stats["origin"]["receipt"]["withheld"],
        json!([]),
        "a plugin-present traversal withholds no optional namespace: {}",
        first.stats
    );
    let alias = binding_local_id(&state.db_pool, provider, "data-flows.objectalias", "7").await?;
    let selector: Uuid =
        sqlx::query_scalar("SELECT id FROM inventory_dataflow_selector WHERE group_id=$1")
            .bind(alias)
            .fetch_one(&state.db_pool)
            .await?;
    let mut aliases = mock.records("data-flows.objectalias").await;
    aliases[0]["ip_addresses"] = json!([]);
    mock.replace_records("data-flows.objectalias", aliases)
        .await;
    let omitted = generation_pull(&state, provider, &reference).await?;
    assert_eq!(omitted.status, SyncStatus::Completed);
    assert_eq!(omitted.stats["reconciliation"]["pending"], json!(0));
    let alias_before: Value =
        sqlx::query_scalar("SELECT to_jsonb(a) FROM inventory_address_group a WHERE id=$1")
            .bind(alias)
            .fetch_one(&state.db_pool)
            .await?;
    let (status, body) = request(
        &router,
        "GET",
        &format!("/api/v1/sync/jobs/{}", omitted.id),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let full_view: Value = serde_json::from_slice(&body)?;
    let confirmed = &full_view["census"];
    assert_eq!(full_view["coverage"]["state"], json!("complete"));
    assert_eq!(confirmed["state"], json!("confirmed"), "{confirmed}");
    assert_eq!(confirmed["observation"]["run_id"], json!(omitted.id));
    assert!(
        confirmed["observation"]["resources"]
            .as_array()
            .is_some_and(|resources| resources.iter().any(|resource| {
                resource["entity"] == json!("data-flows.objectalias") && resource["records"] == 1
            })),
        "the earlier traversal observed the actual ObjectAlias: {confirmed}"
    );
    let before_schema = mock.schema_get_count();
    set_plugin_schema(&mock, false);
    invalidate_mock_schema(&state, &mock).await?;
    let withdrawn = generation_pull(&state, provider, &reference).await?;
    assert_eq!(withdrawn.stats["source_capability"], json!("absent"));
    assert_ne!(
        withdrawn.stats["origin"]["receipt"]["withheld"],
        json!([]),
        "the receipt names the optional namespace this traversal withheld: {}",
        withdrawn.stats
    );
    assert!(mock.schema_get_count() > before_schema);
    let job_paths = [
        format!("/api/v1/sync/jobs/{}", withdrawn.id),
        format!("/api/v1/sync/jobs/latest?provider_id={provider}"),
    ];
    for path in job_paths {
        let (status, body) = request(&router, "GET", &path, None, Some(&cookie)).await?;
        assert_eq!(status, StatusCode::OK, "{path}");
        let view: Value = serde_json::from_slice(&body)?;
        assert_eq!(view["id"], json!(withdrawn.id), "{path}");
        assert_eq!(view["status"], json!("completed"), "{path}");
        assert_eq!(
            view["coverage"],
            json!({"state": "partial", "reasons": ["optional_namespace_withheld"]}),
            "{path}"
        );
        assert_eq!(&view["census"], confirmed, "{path}");
        assert!(
            view["stats"]["origin"]["receipt"].get("counts").is_none(),
            "the partial run must not publish raw resource counts: {path}"
        );
    }
    let alias_withheld: Value =
        sqlx::query_scalar("SELECT to_jsonb(a) FROM inventory_address_group a WHERE id=$1")
            .bind(alias)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        alias_withheld, alias_before,
        "withheld namespace cannot update plugin rows or tags"
    );
    let retained: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM inventory_dataflow_selector WHERE id=$1 AND group_id=$2)",
    )
    .bind(selector)
    .bind(alias)
    .fetch_one(&state.db_pool)
    .await?;
    assert!(retained);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_absence WHERE provider_id=$1 AND native_id=$2",
    )
    .bind(provider)
    .bind(selector)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(count, 0);
    let before_schema = mock.schema_get_count();
    set_plugin_schema(&mock, true);
    invalidate_mock_schema(&state, &mock).await?;
    for _ in 0..2 {
        let returned = generation_pull(&state, provider, &reference).await?;
        assert_eq!(returned.status, SyncStatus::Completed);
        assert_eq!(returned.stats["source_capability"], json!("present"));
        assert_eq!(returned.stats["reconciliation"]["pending"], json!(0));
        assert_eq!(returned.stats["reconciliation"]["confirmed"], json!(0));
    }
    assert!(mock.schema_get_count() > before_schema);
    let retained: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM inventory_dataflow_selector WHERE id=$1 AND group_id=$2)",
    )
    .bind(selector)
    .bind(alias)
    .fetch_one(&state.db_pool)
    .await?;
    assert!(
        retained,
        "a repeated empty list after rediscovery is not proof"
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_absence WHERE provider_id=$1 AND native_id=$2",
    )
    .bind(provider)
    .bind(selector)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(count, 0);
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires owned PostgreSQL and Redis; root runs the complete native fixture"]
async fn actual_target_commits_retain_policy_with_generation_evidence() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = generation_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let source = state
        .repositories
        .sync_providers
        .get_by_id(provider)
        .await?
        .ok_or("provider row missing")?;
    // The shared builder only binds a generation when this exact resolution is
    // sealed and enabled, so the run below commits under real credential evidence.
    let resolved = state
        .services
        .source_service
        .resolve_netbox_source_for_provider(&source)
        .await?;
    assert!(
        resolved.sealed_credential().is_ok(),
        "an API-created provider must store its token as a sealed binding"
    );
    let binding = ProviderGenerationBinding::capture(&source, &resolved)?;
    assert_eq!(binding.provider_id, provider);
    assert_eq!(binding.sync_mode.as_deref(), Some("pull_only"));

    let committed = generation_pull(&state, provider, &reference).await?;
    assert_eq!(committed.status, SyncStatus::Completed);
    let bindings_must_exist = generation_state(&state.db_pool, provider, &suffix).await?;
    assert!(
        bindings_must_exist["bindings"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "a committed retain pull must bind the source rows it imported"
    );
    let identity_before = generation_identity(&state.db_pool, provider).await?;

    // The same unchanging source and mapping commit again under the same generation.
    let repeated = generation_pull(&state, provider, &reference).await?;
    assert_eq!(repeated.status, SyncStatus::Completed);
    // A repeated observation legitimately advances the bookkeeping that names this
    // job; every identity and proof must not move.
    let identity_after = generation_identity(&state.db_pool, provider).await?;
    assert_eq!(
        identity_after["bindings"], identity_before["bindings"],
        "an unchanged source must not rebind any row"
    );
    assert_eq!(
        identity_after["absences"], identity_before["absences"],
        "an unchanged source must not record an absence"
    );
    let before_proofs = identity_before["proofs"]
        .as_array()
        .ok_or("proof projection")?;
    let after_proofs = identity_after["proofs"]
        .as_array()
        .ok_or("proof projection")?;
    assert_eq!(
        after_proofs.len(),
        before_proofs.len(),
        "an unchanged source must not mint or retire a proof"
    );
    for (index, (before, after)) in before_proofs.iter().zip(after_proofs).enumerate() {
        assert_eq!(
            after, before,
            "proof {index} must keep its identity, state and applied digest"
        );
    }
    assert_eq!(completed_jobs(&state.db_pool, provider).await?, 2);
    assert_eq!(failed_jobs(&state.db_pool, provider).await?, 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires owned PostgreSQL and Redis; root runs the complete native fixture"]
async fn actual_target_generation_gate_rejects_changes_after_preparation() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    for (change, expected) in [
        (
            "rotate",
            "sync.credential_revision_stale: the configured credential changed after it was resolved",
        ),
        (
            "rebind",
            "sync.credential_binding_stale: the consumer binding no longer points to the credential that was resolved",
        ),
        (
            "disable",
            "sync.source_generation_stale: the source was disabled",
        ),
        (
            "endpoint",
            "sync.source_generation_stale: the source endpoint or mode changed",
        ),
        (
            "mode",
            "sync.source_generation_stale: the source endpoint or mode changed",
        ),
        ("retire", "sync.source_generation_mapping_changed"),
        ("policy", "sync.source_generation_mapping_changed"),
        ("digest", "sync.source_generation_mapping_changed"),
    ] {
        let suffix = unique_suffix();
        let manifest = generation_manifest(&state, &suffix)?;
        let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
        let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
        let reference = seed_mapping_config(
            &state.repositories.sync_mapping_configurations,
            &manifest,
            provider,
            MappingDirection::Pull,
            MappingTarget::LocalInventory,
            ConflictMode::SourceWins,
        )
        .await?;
        let committed = generation_pull(&state, provider, &reference).await?;
        assert_eq!(committed.status, SyncStatus::Completed);
        let before = generation_state(&state.db_pool, provider, &suffix).await?;
        assert!(
            before["bindings"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
            "{change}: the committed pull must have written target rows"
        );

        // Hold the writer at the advisory lock that opens its target transaction.
        // The blocker keeps one connection out of the application pool and the
        // writer blocks inside its own, so the mid-flight mutations need a
        // connection the two of them cannot exhaust.
        let blocker_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&common::database_url())
            .await?;
        let mut blocker = blocker_pool.begin().await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(provider.to_string())
            .execute(&mut *blocker)
            .await?;
        let source = state
            .repositories
            .sync_providers
            .get_by_id(provider)
            .await?
            .ok_or("provider row missing")?;
        let runner = build_inventory_pull_runner(&state, &source).await?;
        let request = generation_request(&state).await?;
        let wire = reference.to_wire();
        let run = tokio::spawn(async move { runner.run_pull(provider, &wire, request).await });
        generation_wait_for_writer(&blocker_pool, pid).await?;
        let rotated = format!("synthetic-rotated-{suffix}");
        let rebound = format!("synthetic-rebound-{suffix}");
        match change {
            "rotate" => {
                generation_intent(
                    &state.db_pool,
                    provider,
                    SecretFieldIntent::Set,
                    Some(&rotated),
                )
                .await?;
            }
            "rebind" => {
                generation_intent(&state.db_pool, provider, SecretFieldIntent::Clear, None).await?;
                generation_intent(
                    &state.db_pool,
                    provider,
                    SecretFieldIntent::Set,
                    Some(&rebound),
                )
                .await?;
            }
            "disable" => {
                sqlx::query("UPDATE sync_provider SET is_enabled = false WHERE id = $1")
                    .bind(provider)
                    .execute(&state.db_pool)
                    .await?;
            }
            "endpoint" => {
                sqlx::query(
                    "UPDATE sync_provider SET config = jsonb_set(config, '{base_url}', to_jsonb('https://changed.invalid'::text)) WHERE id = $1",
                )
                .bind(provider)
                .execute(&state.db_pool)
                .await?;
            }
            "mode" => {
                sqlx::query(
                    "UPDATE sync_provider SET config = jsonb_set(config, '{sync_mode}', to_jsonb('bidirectional'::text)) WHERE id = $1",
                )
                .bind(provider)
                .execute(&state.db_pool)
                .await?;
            }
            "retire" => {
                sqlx::query(
                    "UPDATE mapping_configurations SET status = 'retired' WHERE logical_id = $1 AND version_id = $2",
                )
                .bind(reference.logical_id)
                .bind(reference.version_id)
                .execute(&state.db_pool)
                .await?;
            }
            "policy" => {
                sqlx::query(
                    "UPDATE mapping_configurations SET absence_policy = 'delete_source_owned' WHERE logical_id = $1 AND version_id = $2",
                )
                .bind(reference.logical_id)
                .bind(reference.version_id)
                .execute(&state.db_pool)
                .await?;
            }
            "digest" => {
                sqlx::query(
                    "UPDATE field_mappings SET source_field = source_field || '_changed' WHERE id = (SELECT fm.id FROM field_mappings fm INNER JOIN entity_mappings em ON em.id = fm.entity_mapping_id WHERE em.mapping_config_logical_id = $1 AND em.mapping_config_version_id = $2 ORDER BY fm.id LIMIT 1)",
                )
                .bind(reference.logical_id)
                .bind(reference.version_id)
                .execute(&state.db_pool)
                .await?;
            }
            other => return Err(format!("unknown generation change '{other}'").into()),
        }
        blocker.rollback().await?;

        let outcome = tokio::time::timeout(Duration::from_secs(30), run)
            .await?
            .expect("the pull task must not panic");
        let error = outcome.expect_err("a changed generation must refuse the commit");
        assert!(
            error.to_string().contains(expected),
            "{change}: expected '{expected}', got {error}"
        );
        assert_eq!(
            generation_state(&state.db_pool, provider, &suffix).await?,
            before,
            "{change}: a refused commit must conserve inventory rows, bindings, ownership proofs and absences"
        );
        assert_eq!(
            completed_jobs(&state.db_pool, provider).await?,
            1,
            "{change}: only the unchanged pull may complete"
        );
        assert_eq!(
            failed_jobs(&state.db_pool, provider).await?,
            1,
            "{change}: the refused pull must leave one failed job"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires owned PostgreSQL and Redis; root runs the complete native fixture"]
async fn actual_builder_refuses_destructive_policy_even_with_complete_generation() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = generation_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    sqlx::query(
        "UPDATE mapping_configurations SET absence_policy = 'delete_source_owned' WHERE logical_id = $1 AND version_id = $2",
    )
    .bind(reference.logical_id)
    .bind(reference.version_id)
    .execute(&state.db_pool)
    .await?;
    let before = generation_state(&state.db_pool, provider, &suffix).await?;

    // A destructive policy with complete generation evidence and no confirmed
    // absence applies nothing: every claim is still present.
    let job = generation_pull(&state, provider, &reference).await?;
    assert_eq!(job.status, SyncStatus::Completed);
    let report = job
        .stats
        .get("reconciliation")
        .ok_or("a configured pull must report its reconciliation")?;
    assert_eq!(report["policy"], json!("delete_source_owned"));
    assert_eq!(report["applied"], json!(0));
    assert_eq!(report["pending"], json!(0));
    assert_eq!(
        generation_state(&state.db_pool, provider, &suffix).await?,
        before,
        "a destructive pull with nothing absent must leave every native row, binding and proof unchanged"
    );
    assert_eq!(completed_jobs(&state.db_pool, provider).await?, 1);
    assert_eq!(failed_jobs(&state.db_pool, provider).await?, 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires owned PostgreSQL and Redis; root runs the complete native fixture"]
async fn approved_vm_removal_cannot_delete_local_dependent() -> TestResult {
    use piping_inventory_domain::inventory::infrastructure::persistence::repositories::native_removal::{
        ApprovedNativeUnit, NativeBlocker, execute_native_removal, plan_native_removal,
    };

    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = generation_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    assert_eq!(
        generation_pull(&state, provider, &reference).await?.status,
        SyncStatus::Completed
    );
    let local = binding_local_id(
        &state.db_pool,
        provider,
        "virtualization.virtual-machines",
        "1",
    )
    .await?;
    let dependent = Uuid::now_v7();
    sqlx::query("INSERT INTO virtualization_vminterface (id, virtual_machine_id, name, _name, description, enabled, custom_field_data) VALUES ($1,$2,'local','local','',true,'{}'::jsonb)")
        .bind(dependent).bind(local).execute(&state.db_pool).await?;
    // A disappearing collection row is no longer an approved removal. Exercise
    // the native dependency gate with an explicitly approved set instead.
    let mut tx = state.db_pool.begin().await?;
    let plan = plan_native_removal(
        &mut tx,
        &[ApprovedNativeUnit {
            table: "virtualization_virtualmachine",
            id: local,
        }],
        &[],
    )
    .await?;
    assert!(
        plan.blockers().iter().any(|blocker| matches!(
            blocker,
            NativeBlocker::RetainedDependent { child_table, count: 1, .. }
                if child_table == "virtualization_vminterface"
        )),
        "{:?}",
        plan.blockers()
    );
    assert!(execute_native_removal(&mut tx, &plan).await.is_err());
    let retained: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM virtualization_virtualmachine v JOIN virtualization_vminterface i ON i.virtual_machine_id=v.id WHERE v.id=$1 AND i.id=$2)")
        .bind(local).bind(dependent).fetch_one(&mut *tx).await?;
    assert!(retained);
    tx.rollback().await?;
    Ok(())
}

async fn seed_historical_junction_absence(
    state: &AppState,
    provider: Uuid,
    reference: &MappingRef,
    holder: Uuid,
    first: &SyncJob,
    last: &SyncJob,
) -> TestResult {
    let source = state
        .repositories
        .sync_providers
        .get_by_id(provider)
        .await?
        .ok_or("missing source")?;
    let resolved = state
        .services
        .source_service
        .resolve_netbox_source_for_provider(&source)
        .await?;
    let binding = ProviderGenerationBinding::capture(&source, &resolved)?;
    let document = state
        .repositories
        .sync_mapping_configurations
        .get_document(reference.logical_id, reference.version_id)
        .await?
        .ok_or("missing mapping")?;
    let CommitOrigin::LiveTraversal { receipt } =
        serde_json::from_value(last.stats["origin"].clone())?
    else {
        return Err("missing live traversal".into());
    };
    let mut entities = receipt
        .traversed()
        .iter()
        .chain(receipt.withheld())
        .map(SourceEntity::as_str)
        .collect::<Vec<_>>();
    entities.sort_unstable();
    let manifest_digest = digest(&serde_json::to_vec(&entities)?);
    let generation = SourceGeneration::seal(&SourceGenerationInputs {
        provider_id: binding.provider_id,
        provider_type: source.provider_type,
        origin: &binding.base_url,
        mapping: document.reference,
        mapping_digest: &document.content_digest(),
        policy: document.absence_policy,
        credential_revision: &binding.credential.revision,
        credential_id: binding.credential.secret_id,
        sync_mode: binding.sync_mode.as_deref().unwrap_or_default(),
        manifest_digest: &manifest_digest,
        source_capability: last.stats["source_capability"].as_str().unwrap_or_default(),
    })?;
    let count: i16 = if first.id == last.id { 1 } else { 2 };
    let written = sqlx::query(
        "INSERT INTO sync_inventory_absence (
             provider_id, unit_kind, native_table, native_id, member_id, member_token,
             source_generation, source_entity, external_id, observation_count,
             first_observed_at, first_observed_job_id, last_observed_at, last_observed_job_id,
             confirmed_at)
         SELECT source_provider_id, unit_kind, native_table, native_id, member_id, member_token,
                $3, source_entity, external_id, $4, now(), $5, now(), $6,
                CASE WHEN $4 = 2 THEN now() END
           FROM sync_inventory_ownership
          WHERE source_provider_id=$1 AND native_id=$2 AND unit_kind='junction_member'
            AND source_entity='extras.custom-fields' AND state='active'",
    )
    .bind(provider)
    .bind(holder)
    .bind(generation.as_str())
    .bind(count)
    .bind(first.id)
    .bind(last.id)
    .execute(&state.db_pool)
    .await?;
    assert_eq!(written.rows_affected(), 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires owned PostgreSQL and Redis; root runs the complete native fixture"]
async fn generation_and_missing_parent_invalidate_member_confirmation() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = generation_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    sqlx::query("UPDATE mapping_configurations SET absence_policy='delete_source_owned' WHERE logical_id=$1 AND version_id=$2")
        .bind(reference.logical_id).bind(reference.version_id).execute(&state.db_pool).await?;
    let initial = generation_pull(&state, provider, &reference).await?;
    assert_eq!(initial.status, SyncStatus::Completed);
    let holder = binding_local_id(&state.db_pool, provider, "extras.custom-fields", "1").await?;
    seed_historical_junction_absence(&state, provider, &reference, holder, &initial, &initial)
        .await?;
    deselect_custom_field_object_type(&mock).await;
    // Model a withheld plugin claim while a different configured generation is
    // observed. Its old counter must be invalidated even though it is unobserved.
    let withheld = Uuid::now_v7();
    let withheld_claim = sqlx::query("INSERT INTO sync_inventory_ownership SELECT (jsonb_populate_record(NULL::sync_inventory_ownership, to_jsonb(o) || jsonb_build_object('id', $3::uuid, 'native_id', $4::uuid, 'source_entity', 'data-flows.applications'))).* FROM sync_inventory_ownership o WHERE source_provider_id=$1 AND native_id=$2 AND unit_kind='junction_member'")
        .bind(provider).bind(holder).bind(Uuid::now_v7()).bind(withheld).execute(&state.db_pool).await?;
    let withheld_count = sqlx::query("INSERT INTO sync_inventory_absence SELECT (jsonb_populate_record(NULL::sync_inventory_absence, to_jsonb(a) || jsonb_build_object('native_id', $3::uuid, 'source_entity', 'data-flows.applications'))).* FROM sync_inventory_absence a WHERE provider_id=$1 AND native_id=$2")
        .bind(provider).bind(holder).bind(withheld).execute(&state.db_pool).await?;
    assert_eq!(withheld_claim.rows_affected(), 1);
    assert_eq!(withheld_count.rows_affected(), 1);
    sqlx::query("UPDATE mapping_configurations SET absence_policy='retain_and_report' WHERE logical_id=$1 AND version_id=$2")
        .bind(reference.logical_id).bind(reference.version_id).execute(&state.db_pool).await?;
    let retained = generation_pull(&state, provider, &reference).await?;
    assert_eq!(retained.status, SyncStatus::Completed);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_absence WHERE provider_id=$1 AND native_id=$2",
    )
    .bind(provider)
    .bind(withheld)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(count, 0);

    let prior = generation_pull(&state, provider, &reference).await?;
    assert_eq!(prior.status, SyncStatus::Completed);
    assert_eq!(prior.stats["reconciliation"]["pending"], 0);
    assert_eq!(prior.stats["reconciliation"]["confirmed"], 0);
    assert_eq!(prior.stats["reconciliation"]["applied"], 0);
    seed_historical_junction_absence(&state, provider, &reference, holder, &retained, &prior)
        .await?;

    let member = content_type_id(&state.db_pool, "dcim", "device").await?;
    let member_exists = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM custom_field_object_type
                           WHERE custom_field_id=$1 AND content_type_id=$2)",
        )
        .bind(holder)
        .bind(member)
        .fetch_one(&state.db_pool)
        .await
    };
    assert!(member_exists().await?);
    // Reasons count active ownership units, not a binding plus its members.
    let (parent_units, owned_member): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE unit_kind='junction_member'
             AND native_table='custom_field_object_type' AND native_id=$2 AND member_id=$3)
         FROM sync_inventory_ownership WHERE source_provider_id=$1 AND state='active'
           AND source_entity='extras.custom-fields' AND external_id='1'",
    )
    .bind(provider)
    .bind(holder)
    .bind(member)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(owned_member, 1);
    let reasons = |job: &SyncJob| {
        serde_json::from_value::<BTreeMap<String, u64>>(
            job.stats["reconciliation"]["reason_codes"].clone(),
        )
    };
    let prior_reasons = reasons(&prior)?;
    mock.set_record_visibility("extras.custom-fields", 1, false)
        .await;
    let hidden = generation_pull(&state, provider, &reference).await?;
    assert_eq!(hidden.status, SyncStatus::Completed);
    assert_eq!(hidden.stats["reconciliation"]["confirmed"], 0);
    assert_eq!(hidden.stats["reconciliation"]["cleared"], 1);
    let hidden_reasons = reasons(&hidden)?;
    let otherwise_missing = prior_reasons
        .get("source_record_not_observed")
        .copied()
        .unwrap_or(0);
    assert_eq!(
        hidden_reasons.get("source_record_not_observed").copied(),
        Some(otherwise_missing + u64::try_from(parent_units)?)
    );
    assert_eq!(
        hidden_reasons.get("unobserved").copied().unwrap_or(0) + u64::try_from(owned_member)?,
        prior_reasons.get("unobserved").copied().unwrap_or(0),
    );
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_absence WHERE provider_id=$1 AND native_id=$2",
    )
    .bind(provider)
    .bind(holder)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(
        remaining, 0,
        "an old confirmation cannot bridge a missing parent"
    );
    assert!(member_exists().await?);
    assert_eq!(
        binding_local_id(&state.db_pool, provider, "extras.custom-fields", "1").await?,
        holder
    );

    mock.set_record_visibility("extras.custom-fields", 1, true)
        .await;
    let returned = generation_pull(&state, provider, &reference).await?;
    assert_eq!(returned.stats["reconciliation"]["pending"], 0);
    assert_eq!(returned.stats["reconciliation"]["confirmed"], 0);

    sqlx::query("UPDATE mapping_configurations SET absence_policy='delete_source_owned' WHERE logical_id=$1 AND version_id=$2")
        .bind(reference.logical_id).bind(reference.version_id).execute(&state.db_pool).await?;
    let resumed = generation_pull(&state, provider, &reference).await?;
    assert_eq!(resumed.stats["reconciliation"]["pending"], 0);
    assert!(member_exists().await?);
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

/// Leave the field definition visible while explicitly removing its object type.
async fn deselect_custom_field_object_type(mock: &MockNetbox) {
    let mut fields = mock.records("extras.custom-fields").await;
    fields[0]["object_types"] = json!([]);
    mock.replace_records("extras.custom-fields", fields).await;
    let mut devices = mock.records("dcim.devices").await;
    for device in &mut devices {
        if let Some(object) = device.as_object_mut() {
            object.remove("custom_fields");
        }
    }
    mock.replace_records("dcim.devices", devices).await;
}

#[tokio::test]
#[ignore = "requires owned PostgreSQL and Redis; root runs the complete native fixture"]
async fn missing_junction_field_breaks_member_confirmation() -> TestResult {
    const DEFINITIONS: &str = "extras.custom-fields";
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = generation_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let mapping = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    sqlx::query("UPDATE mapping_configurations SET absence_policy='delete_source_owned' WHERE logical_id=$1 AND version_id=$2")
        .bind(mapping.logical_id).bind(mapping.version_id).execute(&state.db_pool).await?;
    let initial = generation_pull(&state, provider, &mapping).await?;
    assert_eq!(initial.status, SyncStatus::Completed);
    let pool = &state.db_pool;
    let holder = binding_local_id(pool, provider, DEFINITIONS, "1").await?;
    let member: Uuid = sqlx::query_scalar(
        "SELECT content_type_id FROM custom_field_object_type WHERE custom_field_id=$1",
    )
    .bind(holder)
    .fetch_one(pool)
    .await?;

    let observation = || async {
        sqlx::query_as::<_, (bool, String, Option<i16>)>(
            "SELECT EXISTS (SELECT 1 FROM custom_field_object_type WHERE custom_field_id=$2 AND content_type_id=$3),
                    o.state, a.observation_count
             FROM sync_inventory_ownership o
             LEFT JOIN sync_inventory_absence a
               ON (a.provider_id, a.unit_kind, a.native_table, a.native_id, a.member_id, a.member_token)
                = (o.source_provider_id, o.unit_kind, o.native_table, o.native_id, o.member_id, o.member_token)
             WHERE o.source_provider_id=$1 AND o.unit_kind='junction_member'
               AND o.native_table='custom_field_object_type' AND o.native_id=$2 AND o.member_id=$3",
        )
        .bind(provider)
        .bind(holder)
        .bind(member)
        .fetch_one(pool)
        .await
    };
    let active = |count| (true, "active".to_string(), count);
    assert_eq!(observation().await?, active(None));
    deselect_custom_field_object_type(&mock).await;
    let empty = mock.records(DEFINITIONS).await;
    assert_eq!(empty[0]["id"], 1);
    assert_eq!(empty[0]["object_types"], json!([]));
    let mut omitted = empty.clone();
    omitted[0]
        .as_object_mut()
        .ok_or("field definition must be an object")?
        .remove("object_types");

    seed_historical_junction_absence(&state, provider, &mapping, holder, &initial, &initial)
        .await?;
    assert_eq!(observation().await?, active(Some(1)));
    mock.replace_records(DEFINITIONS, omitted).await;
    let omitted = generation_pull(&state, provider, &mapping).await?;
    assert_eq!(omitted.status, SyncStatus::Completed);
    assert_eq!(omitted.stats["reconciliation"]["cleared"], 1);
    assert_eq!(observation().await?, active(None));
    mock.replace_records(DEFINITIONS, empty).await;
    for _ in 0..2 {
        let job = generation_pull(&state, provider, &mapping).await?;
        assert_eq!(job.status, SyncStatus::Completed);
        assert_eq!(job.stats["reconciliation"]["pending"], 0);
        assert_eq!(job.stats["reconciliation"]["confirmed"], 0);
        assert_eq!(observation().await?, active(None));
    }
    assert_eq!(
        binding_local_id(pool, provider, DEFINITIONS, "1").await?,
        holder
    );
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires owned PostgreSQL and Redis; root runs the complete native fixture"]
async fn incomplete_member_arrays_do_not_confirm_absence() -> TestResult {
    const DEFINITIONS: &str = "extras.custom-fields";
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = generation_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    sqlx::query("UPDATE mapping_configurations SET absence_policy='delete_source_owned' WHERE logical_id=$1 AND version_id=$2")
        .bind(reference.logical_id).bind(reference.version_id).execute(&state.db_pool).await?;
    assert_eq!(
        generation_pull(&state, provider, &reference).await?.status,
        SyncStatus::Completed
    );
    let holder = binding_local_id(&state.db_pool, provider, DEFINITIONS, "1").await?;
    let member: Uuid = sqlx::query_scalar(
        "SELECT content_type_id FROM custom_field_object_type WHERE custom_field_id=$1",
    )
    .bind(holder)
    .fetch_one(&state.db_pool)
    .await?;
    let site = binding_local_id(&state.db_pool, provider, "dcim.sites", "1").await?;
    let tag = binding_local_id(&state.db_pool, provider, "extras.tags", "1").await?;
    let tag_is_present = || {
        sqlx::query_scalar::<_, bool>("SELECT $2 = ANY(tags) FROM dcim_site WHERE id=$1")
            .bind(site)
            .bind(tag.to_string())
            .fetch_one(&state.db_pool)
    };
    assert!(tag_is_present().await?);
    deselect_custom_field_object_type(&mock).await;
    let mut sites = mock.records("dcim.sites").await;
    sites[0]["tags"] = json!([]);
    mock.replace_records("dcim.sites", sites).await;
    let mut edges = mock.records("extras.tagged-objects").await;
    edges.retain(|edge| edge["object_type"] != "dcim.site" || edge["object_id"] != 1);
    mock.replace_records("extras.tagged-objects", edges).await;

    let mut fields = mock.records(DEFINITIONS).await;
    let new_member = content_type_id(&state.db_pool, "dcim", "site").await?;
    assert_ne!(member, new_member);
    let has_member = |id| {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM custom_field_object_type
                           WHERE custom_field_id=$1 AND content_type_id=$2)",
        )
        .bind(holder)
        .bind(id)
        .fetch_one(&state.db_pool)
    };
    for values in [json!(["dcim.site"]), json!(["dcim.site"]), Value::Null] {
        fields[0]["object_types"] = values;
        mock.replace_records(DEFINITIONS, fields.clone()).await;
        let job = generation_pull(&state, provider, &reference).await?;
        assert_eq!(job.status, SyncStatus::Completed);
        assert_eq!(job.stats["reconciliation"]["pending"], 0);
        assert_eq!(job.stats["reconciliation"]["confirmed"], 0);
        assert_eq!(job.stats["reconciliation"]["applied"], 0);
        assert!(has_member(member).await?);
        assert!(has_member(new_member).await?);
        assert!(tag_is_present().await?);
    }
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_ownership
          WHERE source_provider_id=$1 AND state='active' AND
               ((unit_kind='junction_member' AND native_table='custom_field_object_type'
                  AND native_id=$2 AND (member_id=$3 OR member_id=$4))
             OR (unit_kind='tag_membership' AND native_table='dcim_site'
                  AND native_id=$5 AND member_id=$6))",
    )
    .bind(provider)
    .bind(holder)
    .bind(member)
    .bind(new_member)
    .bind(site)
    .bind(tag)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(active, 3);
    assert_eq!(
        binding_local_id(&state.db_pool, provider, DEFINITIONS, "1").await?,
        holder
    );
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires owned PostgreSQL and Redis; root runs the complete native fixture"]
async fn merged_scope_transform_omission_preserves_source_owned_junction_member() -> TestResult {
    const DEFINITIONS: &str = "extras.custom-fields";
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = generation_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let mut document = fixture_mapping_document(
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )?;
    document.absence_policy = AbsencePolicy::DeleteSourceOwned;
    let definition_mapping = document
        .entity_mappings
        .iter()
        .find(|mapping| mapping.source_entity == DEFINITIONS)
        .ok_or("definition entity mapping missing")?
        .id;
    document
        .field_mappings
        .iter_mut()
        .find(|field| {
            field.entity_mapping_id == definition_mapping && field.target_field == "object_types"
        })
        .ok_or("definition object_types mapping missing")?
        .forward_transform_json = json!({
        "op": "tags_merge", "args": [{"field": "object_types"}, {"field": "object_types"}]
    });
    let reference =
        persist_mapping_config(&state.repositories.sync_mapping_configurations, &document).await?;
    assert!(
        mock.records(DEFINITIONS).await[0]["object_types"]
            .as_array()
            .is_some_and(|members| !members.is_empty())
    );

    let pool = &state.db_pool;
    assert_eq!(
        generation_pull(&state, provider, &reference).await?.status,
        SyncStatus::Completed
    );
    let holder = binding_local_id(pool, provider, DEFINITIONS, "1").await?;
    let member: Uuid = sqlx::query_scalar(
        "SELECT content_type_id FROM custom_field_object_type WHERE custom_field_id=$1",
    )
    .bind(holder)
    .fetch_one(pool)
    .await?;
    let observation = || async {
        sqlx::query_as::<_, (Uuid, bool, String, Option<i16>)>(
            "SELECT o.id,
                    EXISTS (SELECT 1 FROM custom_field_object_type WHERE custom_field_id=$2 AND content_type_id=$3),
                    o.state, a.observation_count
             FROM sync_inventory_ownership o
             LEFT JOIN sync_inventory_absence a
               ON (a.provider_id, a.unit_kind, a.native_table, a.native_id, a.member_id, a.member_token)
                = (o.source_provider_id, o.unit_kind, o.native_table, o.native_id, o.member_id, o.member_token)
             WHERE o.source_provider_id=$1 AND o.unit_kind='junction_member'
               AND o.native_table='custom_field_object_type' AND o.native_id=$2 AND o.member_id=$3",
        )
        .bind(provider)
        .bind(holder)
        .bind(member)
        .fetch_one(pool)
        .await
    };
    let (proof, present, status, absence) = observation().await?;
    assert_eq!((present, status.as_str(), absence), (true, "active", None));
    let active = |count| (proof, true, "active".to_string(), count);

    deselect_custom_field_object_type(&mock).await;
    let empty = mock.records(DEFINITIONS).await;
    assert_eq!(empty[0]["object_types"], json!([]));
    let mut omitted = empty.clone();
    omitted[0]
        .as_object_mut()
        .ok_or("field definition must be an object")?
        .remove("object_types");
    mock.replace_records(DEFINITIONS, omitted).await;
    for _ in 0..2 {
        assert_eq!(
            generation_pull(&state, provider, &reference).await?.status,
            SyncStatus::Completed
        );
    }
    assert_eq!(
        observation().await?,
        active(None),
        "neither omitted pull may treat the merged [] as observed"
    );
    assert_eq!(
        binding_local_id(pool, provider, DEFINITIONS, "1").await?,
        holder
    );

    mock.replace_records(DEFINITIONS, empty).await;
    for _ in 0..2 {
        assert_eq!(
            generation_pull(&state, provider, &reference).await?.status,
            SyncStatus::Completed
        );
        assert_eq!(
            observation().await?,
            active(None),
            "an empty result without a completeness guarantee must retain the member"
        );
    }
    assert_eq!(
        binding_local_id(pool, provider, DEFINITIONS, "1").await?,
        holder,
        "the parent binding survives the empty input"
    );
    let parent: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM custom_field WHERE id=$1)")
        .bind(holder)
        .fetch_one(pool)
        .await?;
    assert!(parent);
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires owned PostgreSQL and Redis; root runs the complete native fixture"]
async fn acl_hidden_vm_is_retained_and_updates_when_visible_again() -> TestResult {
    const SOURCE: &str = "virtualization.virtual-machines";
    const COLLECTION: &str = "/api/virtualization/virtual-machines/";
    const UPDATED: &str = "description after ACL restoration";

    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = generation_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    sqlx::query(
        "UPDATE mapping_configurations SET absence_policy = 'delete_source_owned' WHERE logical_id = $1 AND version_id = $2",
    )
    .bind(reference.logical_id)
    .bind(reference.version_id)
    .execute(&state.db_pool)
    .await?;

    let first = generation_pull(&state, provider, &reference).await?;
    assert_eq!(first.status, SyncStatus::Completed);
    let local = binding_local_id(&state.db_pool, provider, SOURCE, "1").await?;
    let native_state = |pool: sqlx::PgPool| async move {
        let snapshot: Value = sqlx::query_scalar(
            "SELECT jsonb_build_object(\
             'vm', (SELECT to_jsonb(v) FROM virtualization_virtualmachine v WHERE v.id=$2), \
             'binding', (SELECT to_jsonb(b) FROM sync_inventory_binding b \
                         WHERE b.domain_id=$1 AND b.source_entity=$3 AND b.external_id='1'), \
             'ownership', (SELECT jsonb_agg(to_jsonb(o) ORDER BY o.id) FROM sync_inventory_ownership o \
                           WHERE o.source_provider_id=$1 AND o.native_table='virtualization_virtualmachine' \
                             AND o.native_id=$2 AND o.unit_kind='record'))",
        )
        .bind(provider)
        .bind(local)
        .bind(SOURCE)
        .fetch_one(&pool)
        .await?;
        Ok::<Value, sqlx::Error>(snapshot)
    };
    let before = native_state(state.db_pool.clone()).await?;
    assert_eq!(before["vm"]["id"], json!(local));
    assert_eq!(before["binding"]["local_id"], json!(local));
    assert_eq!(before["ownership"][0]["state"], "active");
    let identity_before = generation_identity(&state.db_pool, provider).await?;
    let requests_before = mock.requested(COLLECTION).await;

    // ACL changes which records the fixture serves, not its stored data or our
    // provider, credential, mapping or policy.
    mock.set_record_visibility(SOURCE, 1, false).await;
    let mut hidden_pulls = Vec::new();
    for _ in 0..2 {
        let job = generation_pull(&state, provider, &reference).await?;
        assert_eq!(job.status, SyncStatus::Completed);
        assert_eq!(
            native_state(state.db_pool.clone()).await?,
            before,
            "a collection that cannot see this VM cannot remove or rewrite it, its binding or its active proof"
        );
        hidden_pulls.push(job);
    }
    assert_eq!(mock.requested(COLLECTION).await - requests_before, 2);
    assert_eq!(
        generation_identity(&state.db_pool, provider).await?,
        identity_before,
        "visibility changes alone cannot change binding identities, ownership or durable absence evidence"
    );
    for job in hidden_pulls {
        let report = &job.stats["reconciliation"];
        assert_eq!(report["policy"], "delete_source_owned");
        assert_eq!(report["pending"], 0, "{report}");
        assert_eq!(report["confirmed"], 0, "{report}");
        assert_eq!(report["applied"], 0, "{report}");
        assert_eq!(
            report["reason_codes"]["source_record_not_observed"], 1,
            "{report}"
        );
    }

    let mut records = mock.records(SOURCE).await;
    assert_eq!(records[0]["id"], 1);
    records[0]["description"] = json!(UPDATED);
    mock.replace_records(SOURCE, records).await;
    mock.set_record_visibility(SOURCE, 1, true).await;
    let restored = generation_pull(&state, provider, &reference).await?;
    assert_eq!(restored.status, SyncStatus::Completed);
    let after = native_state(state.db_pool.clone()).await?;
    assert_eq!(after["vm"]["id"], json!(local));
    assert_eq!(after["vm"]["description"], UPDATED);
    assert_eq!(after["binding"]["local_id"], json!(local));
    assert_eq!(after["ownership"].as_array().map(Vec::len), Some(1));
    assert_eq!(after["ownership"][0]["id"], before["ownership"][0]["id"]);
    assert_eq!(after["ownership"][0]["state"], "active");
    assert_ne!(
        after["ownership"][0]["last_applied_digest"],
        before["ownership"][0]["last_applied_digest"]
    );
    assert_eq!(restored.stats["reconciliation"]["applied"], 0);
    assert_eq!(mock.requested(&format!("{COLLECTION}1/")).await, 0);
    assert_eq!(mock.write_count(), 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL, Redis and a loopback NetBox fixture"]
async fn due_source_principal_schedule_commits_a_native_snapshot() -> TestResult {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_test_writer()
        .try_init();
    let harness = isolated_app::harness_with("pip756_due_pull", 15, |settings| {
        settings.server.bind = "127.0.0.1:0".into();
    })
    .await?;
    let state = &harness.state;
    let pool = &state.db_pool;
    let suffix = unique_suffix();
    let manifest = generation_site_manifest(state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = create_provider_via_api(&harness.app, &harness.cookie, &mock.base_url).await?;
    let mapping = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let body = json!({
        "provider_id": provider,
        "mapping_version": mapping.to_wire(),
        "cron_expression": "0 0 * * *",
        "timezone": "UTC"
    })
    .to_string();
    let (status, body) = request(
        &harness.app,
        "POST",
        "/api/v1/sync/pull-schedules",
        Some(&body),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let body: Value = serde_json::from_slice(&body)?;
    let schedule: Uuid = serde_json::from_value(body["id"].clone())?;
    assert_eq!(body["principal_method"], "service_principal");
    let (principal, user, token, attached): (Uuid, Option<Uuid>, Option<Uuid>, Uuid) = sqlx::query_as(
        "UPDATE sync_pull_schedule s SET next_run_at=now()-interval '1 second' \
         FROM sync_provider p WHERE s.id=$1 AND p.id=s.provider_id \
         RETURNING s.service_principal_id,s.principal_user_id,s.principal_token_id,p.service_principal_id",
    )
    .bind(schedule)
    .fetch_one(pool)
    .await?;
    assert_eq!((principal, user, token), (attached, None, None));

    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let mut server = tokio::spawn(piping_backend::app::serve(state.clone(), async move {
        let _ = stopped.await;
    }));
    let observed: TestResult = async {
        let (status, job, code): (String, Option<Uuid>, Option<String>) =
            tokio::time::timeout(Duration::from_secs(30), async {
                let mut tick = tokio::time::interval(Duration::from_millis(100));
                loop {
                    tick.tick().await;
                    let outcome = sqlx::query_as(
                        "SELECT status,job_id,result_code FROM sync_pull_schedule_occurrence \
                         WHERE schedule_id=$1 AND status IN ('completed','failed','skipped')",
                    )
                    .bind(schedule)
                    .fetch_optional(pool)
                    .await?;
                    if let Some(outcome) = outcome {
                        return Ok::<_, sqlx::Error>(outcome);
                    }
                }
            })
            .await
            .map_err(|_| "pull schedule did not reach a terminal occurrence")??;
        if status != "completed" || code.as_deref() != Some("COMPLETED") {
            return Err(format!("scheduled pull finished as {status} ({code:?})").into());
        }
        let job = job.ok_or("completed occurrence has no job")?;
        let sites: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sync_job j \
             JOIN sync_inventory_binding b ON b.last_seen_job_id=j.id \
             JOIN dcim_site s ON s.id=b.local_id \
             WHERE j.id=$1 AND j.status='completed' AND j.provider_id=$2 AND b.domain_id=$2 \
               AND b.source_entity=$3 AND b.target_entity=$4",
        )
        .bind(job)
        .bind(provider)
        .bind(InventoryEntity::Site.source_key())
        .bind(InventoryEntity::Site.target_key())
        .fetch_one(pool)
        .await?;
        assert_eq!(
            sites, 1,
            "one native Site with the scheduled job's source binding"
        );
        let receipts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_event WHERE target_type='sync_job' AND target_id=$1",
        )
        .bind(job)
        .fetch_one(pool)
        .await?;
        assert_eq!(receipts, 1, "one completion receipt for the committed job");
        let (event_type, actor_kind, actor_user, actor_principal, metadata): (
            String,
            String,
            Option<Uuid>,
            Option<Uuid>,
            Value,
        ) = sqlx::query_as(
            "SELECT event_type,actor_kind,actor_user_id,actor_service_principal_id,metadata \
             FROM audit_event WHERE target_type='sync_job' AND target_id=$1",
        )
        .bind(job)
        .fetch_one(pool)
        .await?;
        assert_eq!(event_type, "sync.pull.completed");
        assert_eq!(actor_kind, "service_principal");
        assert_eq!(
            (actor_user, actor_principal),
            (None, Some(principal)),
            "the receipt names the source principal, never a user"
        );
        assert_eq!(metadata["provider_id"], json!(provider));
        assert_eq!(metadata["domain_id"], json!(provider));
        assert_eq!(metadata["audit_context"]["outcome"], "succeeded");
        assert_eq!(metadata["audit_context"]["emitter"]["kind"], "worker");
        let job_mapping_version: String =
            sqlx::query_scalar("SELECT mapping_version FROM sync_job WHERE id=$1")
                .bind(job)
                .fetch_one(pool)
                .await?;
        assert_eq!(
            metadata["mapping_version"],
            json!(job_mapping_version),
            "the receipt names the mapping the committed job recorded"
        );
        assert_eq!(mock.write_count(), 0, "pull must not write to the provider");
        Ok(())
    }
    .await;
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(15), &mut server).await???;
    isolated_app::shutdown(harness).await?;
    observed
}

#[tokio::test]
#[ignore = "requires owned PostgreSQL and Redis; root runs the complete native fixture"]
async fn scheduled_occurrence_lost_after_preparation_rolls_back_actual_target() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let user: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
        .bind(TEST_ADMIN_USERNAME)
        .fetch_one(&state.db_pool)
        .await?;
    for loss in ["expired", "cancelled"] {
        let suffix = unique_suffix();
        let manifest = generation_manifest(&state, &suffix)?;
        let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
        let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
        let reference = seed_mapping_config(
            &state.repositories.sync_mapping_configurations,
            &manifest,
            provider,
            MappingDirection::Pull,
            MappingTarget::LocalInventory,
            ConflictMode::SourceWins,
        )
        .await?;
        let committed = generation_pull(&state, provider, &reference).await?;
        assert_eq!(committed.status, SyncStatus::Completed);
        let before = generation_state(&state.db_pool, provider, &suffix).await?;

        let repository = SqlxPullScheduleRepository::new(state.db_pool.clone());
        let now = repository.database_now().await?;
        let due = now - chrono::Duration::minutes(1);
        let schedule = sqlx::query_as::<_, PullSchedule>(
            "INSERT INTO sync_pull_schedule (id, provider_id, mapping_logical_id, mapping_version_id, \
             principal_method, principal_user_id, cron_expression, timezone, next_run_at) \
             VALUES ($1, $2, $3, $4, 'session', $5, '* * * * *', 'UTC', $6) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(provider)
        .bind(reference.logical_id)
        .bind(reference.version_id)
        .bind(user)
        .bind(due)
        .fetch_one(&state.db_pool)
        .await?;
        let lease_id = Uuid::now_v7();
        assert!(
            repository
                .claim_due(
                    schedule.id,
                    due,
                    Some(now + chrono::Duration::minutes(1)),
                    lease_id,
                    60,
                )
                .await?
                .is_some(),
            "{loss}: the throwaway schedule must be claimable"
        );
        let occurrence = Arc::new(PullOccurrenceLease {
            repository: repository.clone(),
            schedule_id: schedule.id,
            scheduled_for: due,
            lease_id,
            ttl_seconds: 60,
        });

        let blocker_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&common::database_url())
            .await?;
        let mut blocker = blocker_pool.begin().await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(provider.to_string())
            .execute(&mut *blocker)
            .await?;
        let source = state
            .repositories
            .sync_providers
            .get_by_id(provider)
            .await?
            .ok_or("provider row missing")?;
        let runner = build_inventory_pull_runner(&state, &source).await?;
        let request = generation_request(&state).await?;
        let wire = reference.to_wire();
        let run = tokio::spawn(async move {
            runner
                .run_scheduled(provider, &wire, request.into(), occurrence)
                .await
        });
        generation_wait_for_writer(&blocker_pool, pid).await?;
        let lost = match loss {
            "expired" => sqlx::query(
                "UPDATE sync_pull_schedule_occurrence SET lease_expires_at = clock_timestamp() - interval '1 second' WHERE schedule_id = $1 AND scheduled_for = $2 AND lease_id = $3",
            )
            .bind(schedule.id)
            .bind(due)
            .bind(lease_id)
            .execute(&state.db_pool)
            .await?,
            "cancelled" => {
                // Cancellation is the owner's operation: a cancelled schedule is
                // disabled in the same statement, which its own constraint enforces.
                assert!(
                    repository.cancel(schedule.id).await?,
                    "cancelled: the schedule must be active before cancelling"
                );
                sqlx::query("SELECT 1").execute(&state.db_pool).await?
            }
            other => return Err(format!("unknown occurrence loss '{other}'").into()),
        };
        assert_eq!(lost.rows_affected(), 1, "{loss}: the loss must land");
        blocker.rollback().await?;

        let error = tokio::time::timeout(Duration::from_secs(30), run)
            .await?
            .expect("the scheduled pull task must not panic")
            .expect_err("a lost occurrence must refuse the commit");
        assert!(
            error
                .to_string()
                .contains("Schedule occurrence lease was lost or cancelled"),
            "{loss}: {error}"
        );
        assert_eq!(
            generation_state(&state.db_pool, provider, &suffix).await?,
            before,
            "{loss}: a lost occurrence must conserve every native row it observed"
        );
        assert_eq!(completed_jobs(&state.db_pool, provider).await?, 1);
        assert_eq!(failed_jobs(&state.db_pool, provider).await?, 1);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// PIP-368: admitted native import mutations authorize current request rights
// ---------------------------------------------------------------------------

fn site_only_manifest(suffix: &str) -> Result<Value, TestError> {
    let mut manifest = synthetic_manifest(suffix)?;
    let site = manifest["resources"]["dcim.sites"].clone();
    manifest["resources"] = json!({"dcim.sites": site});
    Ok(manifest)
}

async fn run_site_pull_as(
    state: &AppState,
    mock: &MockNetbox,
    provider: Uuid,
    reference: &MappingRef,
    context: RequestContext,
) -> Result<SyncJob, AppError> {
    // This fixture approves only Site. Its synthetic rows must not reference
    // Tag rows outside that approved source graph.
    let mut sites = mock.records("dcim.sites").await;
    for site in &mut sites {
        site["tags"] = json!([]);
    }
    mock.replace_records("dcim.sites", sites).await;
    run_pull_direct_sources_as(
        state,
        mock,
        provider,
        reference,
        vec![SourceEntity::new("dcim.sites").expect("canonical site source")],
        context,
    )
    .await
}

/// A manufacturer-only manifest: the same synthetic source entry, no other
/// resource the fixture does not approve.
fn manufacturer_only_manifest(suffix: &str) -> Result<Value, TestError> {
    let mut manifest = synthetic_manifest(suffix)?;
    let manufacturers = manifest["resources"]["dcim.manufacturers"].clone();
    manifest["resources"] = json!({"dcim.manufacturers": manufacturers});
    Ok(manifest)
}

/// The manufacturer's natural-key slug of the synthetic source row.
fn manufacturer_manifest_slug(manifest: &Value) -> Result<String, TestError> {
    manifest["resources"]["dcim.manufacturers"]["records"][0]["slug"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "manufacturer slug missing".into())
}

async fn run_manufacturer_pull_as(
    state: &AppState,
    mock: &MockNetbox,
    provider: Uuid,
    reference: &MappingRef,
    context: RequestContext,
) -> Result<SyncJob, AppError> {
    // This fixture approves only Manufacturer. Its synthetic rows must not
    // reference Tag rows outside that approved source graph.
    let mut manufacturers = mock.records("dcim.manufacturers").await;
    for manufacturer in &mut manufacturers {
        manufacturer["tags"] = json!([]);
    }
    mock.replace_records("dcim.manufacturers", manufacturers)
        .await;
    run_pull_direct_sources_as(
        state,
        mock,
        provider,
        reference,
        vec![SourceEntity::new("dcim.manufacturers").expect("canonical manufacturer source")],
        context,
    )
    .await
}

/// A platform-only manifest whose synthetic row references source manufacturer
/// id 1. The manufacturer prerequisite is bound locally by the test.
fn platform_only_manifest(suffix: &str) -> Result<Value, TestError> {
    let mut manifest = synthetic_manifest(suffix)?;
    let name = format!("synthetic-platform-{suffix}");
    manifest["resources"] = json!({
        "dcim.platforms": {
            "api_path": "/api/dcim/platforms/",
            "records": [{
                "id": 1,
                "name": name,
                "slug": name,
                "description": "",
                "comments": "",
                "manufacturer": {"id": 1},
                "tags": []
            }]
        }
    });
    Ok(manifest)
}

fn platform_manifest_slug(manifest: &Value) -> Result<String, TestError> {
    manifest["resources"]["dcim.platforms"]["records"][0]["slug"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "platform slug missing".into())
}

async fn run_platform_pull_as(
    state: &AppState,
    mock: &MockNetbox,
    provider: Uuid,
    reference: &MappingRef,
    context: RequestContext,
) -> Result<SyncJob, AppError> {
    // This fixture approves only Platform. Its synthetic rows must not
    // reference Tag rows outside that approved source graph.
    let mut platforms = mock.records("dcim.platforms").await;
    for platform in &mut platforms {
        platform["tags"] = json!([]);
    }
    mock.replace_records("dcim.platforms", platforms).await;
    run_pull_direct_sources_as(
        state,
        mock,
        provider,
        reference,
        vec![SourceEntity::new("dcim.platforms").expect("canonical platform source")],
        context,
    )
    .await
}

/// A device-role-only manifest whose single synthetic row carries no outbound
/// reference: the REST payload has none either, so this is the admitted baseline.
fn device_role_only_manifest(suffix: &str) -> Result<Value, TestError> {
    let mut manifest = synthetic_manifest(suffix)?;
    let roles = manifest["resources"]["dcim.device-roles"].clone();
    manifest["resources"] = json!({"dcim.device-roles": roles});
    Ok(manifest)
}

fn device_role_manifest_slug(manifest: &Value) -> Result<String, TestError> {
    manifest["resources"]["dcim.device-roles"]["records"][0]["slug"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "device role slug missing".into())
}

async fn run_device_role_pull_as(
    state: &AppState,
    mock: &MockNetbox,
    provider: Uuid,
    reference: &MappingRef,
    context: RequestContext,
) -> Result<SyncJob, AppError> {
    // This fixture approves only Device Role. Its synthetic rows must not
    // reference Tag rows outside that approved source graph.
    let mut roles = mock.records("dcim.device-roles").await;
    for role in &mut roles {
        role["tags"] = json!([]);
    }
    mock.replace_records("dcim.device-roles", roles).await;
    run_pull_direct_sources_as(
        state,
        mock,
        provider,
        reference,
        vec![SourceEntity::new("dcim.device-roles").expect("canonical device role source")],
        context,
    )
    .await
}

/// A device-type-only manifest whose synthetic row references source
/// manufacturer id 1. The manufacturer prerequisite is bound locally by the
/// test.
fn device_type_only_manifest(suffix: &str) -> Result<Value, TestError> {
    let mut manifest = synthetic_manifest(suffix)?;
    let device_types = manifest["resources"]["dcim.device-types"].clone();
    manifest["resources"] = json!({"dcim.device-types": device_types});
    Ok(manifest)
}

fn device_type_manifest_slug(manifest: &Value) -> Result<String, TestError> {
    manifest["resources"]["dcim.device-types"]["records"][0]["slug"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "device type slug missing".into())
}

async fn run_device_type_pull_as(
    state: &AppState,
    mock: &MockNetbox,
    provider: Uuid,
    reference: &MappingRef,
    context: RequestContext,
) -> Result<SyncJob, AppError> {
    // This fixture approves only Device Type. Its synthetic rows must not
    // reference Tag rows outside that approved source graph.
    let mut device_types = mock.records("dcim.device-types").await;
    for device_type in &mut device_types {
        device_type["tags"] = json!([]);
    }
    mock.replace_records("dcim.device-types", device_types)
        .await;
    run_pull_direct_sources_as(
        state,
        mock,
        provider,
        reference,
        vec![SourceEntity::new("dcim.device-types").expect("canonical device type source")],
        context,
    )
    .await
}

async fn insert_import_policy(
    pool: &sqlx::PgPool,
    role: Uuid,
    effect: &str,
    actions: Value,
    resources: Value,
    constraints: Option<Value>,
) -> Result<Uuid, TestError> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO rbac_policy (id,name,effect,actions,resource_types,constraints,subjects,resources,enabled) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,true)",
    )
    .bind(id)
    .bind(format!("pip368-import-{}", unique_suffix()))
    .bind(effect)
    .bind(actions)
    .bind(json!(["INVENTORY"]))
    .bind(constraints)
    .bind(json!([format!("role:{role}")]))
    .bind(resources)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn bump_import_policy_cache() -> TestResult {
    let mut redis = common::build_test_redis().await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    Ok(())
}

async fn restricted_import_context(
    state: &AppState,
    grants: &[(Value, Value)],
) -> Result<(Uuid, Uuid, RequestContext), TestError> {
    let user = Uuid::now_v7();
    let username = format!("pip368-import-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')",
    )
    .bind(user)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(&state.db_pool)
    .await?;
    let role = Uuid::now_v7();
    sqlx::query("INSERT INTO rbac_role (id,name,description) VALUES ($1,$2,NULL)")
        .bind(role)
        .bind(format!("pip368-import-{role}"))
        .execute(&state.db_pool)
        .await?;
    sqlx::query(
        "INSERT INTO rbac_role_assignment (id,user_id,group_id,role_id) VALUES ($1,$2,NULL,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(user)
    .bind(role)
    .execute(&state.db_pool)
    .await?;
    for (actions, resources) in grants {
        insert_import_policy(
            &state.db_pool,
            role,
            "allow",
            actions.clone(),
            resources.clone(),
            None,
        )
        .await?;
    }
    bump_import_policy_cache().await?;
    let context = RequestContext::new(
        Some(user),
        "session".to_string(),
        None,
        Uuid::now_v7().to_string(),
        RequestAuth::default(),
    );
    Ok((user, role, context))
}

fn broad_import_grants() -> Vec<(Value, Value)> {
    vec![
        (json!(["EXECUTE"]), json!(["inventory:*"])),
        (json!(["READ"]), json!(["inventory:*"])),
        (json!(["CREATE"]), json!(["inventory:*"])),
        (json!(["UPDATE"]), json!(["inventory:*"])),
    ]
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn import_execute_grant_is_not_an_object_create_grant() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = site_only_manifest(&suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let (_, role, context) = restricted_import_context(
        &state,
        &[
            (json!(["EXECUTE"]), json!(["inventory:*"])),
            (json!(["READ"]), json!(["inventory:*"])),
        ],
    )
    .await?;
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        None,
    )
    .await?;
    bump_import_policy_cache().await?;
    let result = run_site_pull_as(&state, &mock, provider, &reference, context).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    assert_eq!(binding_count(&state.db_pool, provider).await?, 0);
    Ok(())
}

/// A selector owner's binding is durable-domain identity, not transport identity.
///
/// This is a real writer/database integration case: it prepares the canonical
/// `LocalInventoryBatch` and calls the public [`LocalInventoryTarget::commit_pull`]
/// with the real request authoriser, so `commit_pull_locked`, its owner lookup and
/// the runtime `domain_id` binding query all run for real. It is not a fresh
/// NetBox collector or approval proof; the accepted collector and approval
/// receipts are unchanged.
///
/// The transport that delivers the record and the domain the batch writes carry
/// different UUIDs. A planned flow whose external id is bound to a row that
/// disappeared is refused by the canonical preflight (`target_graph_blocked`),
/// and the same batch without that binding takes the plan-creation path, which
/// runs the owner lookup's runtime `domain_id` query and proves the transport
/// UUID is not a binding identity.
///
/// This is a real writer/database integration case, not a NetBox collector or
/// approval proof; the accepted collector and approval receipts are unchanged.
/// The late `MISSING_BOUND_OWNER` guard itself is covered by the
/// `selector_references` module control.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn pull_recognises_bound_selector_owner_under_durable_domain() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let provider = Uuid::now_v7();
    let domain = Uuid::now_v7();
    assert_ne!(provider, domain, "the fixture separates the two identities");
    seed_domain_and_transport(&state.db_pool, domain, provider).await?;

    let manifest = json!({
        "resources": {
            "data-flows.dataflows": {
                "api_path": "/api/plugins/data-flows/dataflows/",
                "records": [selector_owner_flow(&suffix, 9), selector_owner_flow(&suffix, 10)]
            }
        }
    });
    let snapshot = selector_owner_snapshot(domain, &suffix)?;
    let mut document = fixture_mapping_document(
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )?;
    document.source_domain_id = domain;
    persist_mapping_config(&state.repositories.sync_mapping_configurations, &document).await?;
    let catalog = LocalInventoryCatalog::new(state.db_pool.clone());
    let request = generation_request(&state).await?;
    let prepare_batch = |catalog: &LocalInventoryCatalog, document: &MappingConfigDocument| {
        LocalInventoryTarget::prepare(catalog, document, &snapshot)
    };

    // Flow 9 is bound to a local row that no longer exists; the plan expects an
    // update of that owner, so the missing row must refuse the commit.
    let missing = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO sync_inventory_binding \
         (domain_id, source_entity, external_id, target_entity, local_id) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(domain)
    .bind(InventoryEntity::Dataflow.source_key())
    .bind("9")
    .bind(InventoryEntity::Dataflow.target_key())
    .bind(missing)
    .execute(&state.db_pool)
    .await?;

    let job = seed_commit_job(&state, provider, &document).await?;
    let refusal = catalog
        .commit_pull(CommitPull {
            job,
            batch: prepare_batch(&catalog, &document)?,
            traversal: None,
            authorisation: commit_authorisation(&state, domain, &request).await?,
            completion_actor: None,
        })
        .await
        .expect_err("a binding to a missing owner row must refuse the commit");
    // The canonical preflight runs before the selector owner lock, so the missing
    // bound row is refused here as a blocked target graph. The late owner guard
    // (`MISSING_BOUND_OWNER`) is covered by the selector-references unit control.
    let AppError::Validation(payload) = &refusal else {
        return Err(format!("expected a preflight refusal, got {refusal:?}").into());
    };
    let findings: Value = serde_json::from_str(payload)?;
    assert_eq!(
        findings["code"], "inventory_preflight:target_graph_blocked",
        "{findings}"
    );
    let codes: Vec<&str> = findings["findings"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["code"].as_str())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        codes.contains(&"target_bindings_invalid"),
        "the blocked plan must name the invalid binding: {findings}"
    );
    let stored_flows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM inventory_dataflow WHERE name LIKE $1")
            .bind(format!("selector-owner-{suffix}%"))
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(stored_flows, 0, "a refused commit stores no flow");
    assert_eq!(
        binding_count(&state.db_pool, domain).await?,
        1,
        "only the seeded binding exists under the domain"
    );

    // Control: the same batch without the stale binding creates both owners.
    sqlx::query("DELETE FROM sync_inventory_binding WHERE domain_id=$1 AND local_id=$2")
        .bind(domain)
        .bind(missing)
        .execute(&state.db_pool)
        .await?;
    let job = seed_commit_job(&state, provider, &document).await?;
    let committed = catalog
        .commit_pull(CommitPull {
            job,
            batch: prepare_batch(&catalog, &document)?,
            traversal: None,
            authorisation: commit_authorisation(&state, domain, &request).await?,
            completion_actor: None,
        })
        .await?;
    assert_eq!(committed.status, SyncStatus::Completed);
    let created_flows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM inventory_dataflow WHERE name LIKE $1")
            .bind(format!("selector-owner-{suffix}%"))
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(created_flows, 2, "the plan creates both selector owners");
    let bound_by_domain: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity=$2",
    )
    .bind(domain)
    .bind(InventoryEntity::Dataflow.source_key())
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(
        bound_by_domain, 2,
        "bindings are stored under the durable domain"
    );
    let bound_by_transport: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sync_inventory_binding WHERE domain_id=$1")
            .bind(provider)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        bound_by_transport, 0,
        "the transport UUID is not a binding identity"
    );
    Ok(())
}

/// Two data-flow records in the canonical target shape. `id` is the source
/// identity and stays out of the mapped fields, exactly as the collector hands
/// the record to the writer.
fn selector_owner_snapshot(domain: Uuid, suffix: &str) -> Result<SourceSnapshot, TestError> {
    let mut records = Vec::new();
    for id in [9_u64, 10] {
        let mut value = selector_owner_flow(suffix, id);
        let fields = value.as_object_mut().ok_or("record object")?;
        fields.remove("id");
        let identity = SourceIdentity::new(
            domain,
            SourceEntity::new(InventoryEntity::Dataflow.source_key())?,
            id.to_string(),
        )?;
        records.push(SourceRecord::new(identity, fields.clone()));
    }
    Ok(SourceSnapshot {
        coverage: None,
        records,
    })
}

/// One durable domain and the transport that writes it, with no probe provider.
///
/// The domain is first provisioned through the canonical write path and that
/// transport is removed again, so the durable domain and its inventory_source
/// principal outlive it; the fixture's transport then attaches to that retained
/// identity while keeping its own UUID.
async fn seed_domain_and_transport(
    pool: &sqlx::PgPool,
    domain: Uuid,
    provider: Uuid,
) -> Result<(), TestError> {
    let providers = SqlxProviderRepository::new(pool.clone());
    providers
        .create(Provider {
            id: domain,
            domain_id: domain,
            name: format!("pip368-domain-{domain}"),
            provider_type: ProviderType::Netbox,
            config: json!({}),
            is_enabled: false,
        })
        .await?;
    providers.delete(domain).await?;
    providers
        .create(Provider {
            id: provider,
            domain_id: domain,
            name: format!("pip368-transport-{provider}"),
            provider_type: ProviderType::Netbox,
            config: json!({
                "base_url": "http://127.0.0.1:9",
                "api_token": format!("pip368-token-{}", Uuid::now_v7().simple()),
                "page_size": 100,
                "sync_mode": "pull_only"
            }),
            is_enabled: true,
        })
        .await?;
    Ok(())
}

/// The running job row `commit_pull_locked` updates and completes.
async fn seed_commit_job(
    state: &AppState,
    provider: Uuid,
    document: &MappingConfigDocument,
) -> Result<SyncJob, TestError> {
    let job = SyncJob {
        id: Uuid::now_v7(),
        provider_id: provider,
        mapping_version: document.reference.to_wire(),
        status: SyncStatus::Running,
        started_at: Some(Utc::now()),
        finished_at: None,
        stats: json!({}),
    };
    sqlx::query(
        "INSERT INTO sync_job(id,provider_id,mapping_version,status,started_at,stats) \
         VALUES ($1,$2,$3,'running',$4,'{}'::jsonb)",
    )
    .bind(job.id)
    .bind(job.provider_id)
    .bind(&job.mapping_version)
    .bind(job.started_at)
    .execute(&state.db_pool)
    .await?;
    Ok(job)
}

/// The production request authorizer: lease plus the canonical policy owner.
async fn commit_authorisation(
    state: &AppState,
    domain: Uuid,
    request: &RequestContext,
) -> Result<Arc<dyn InventoryCommitAuthorisation>, TestError> {
    let lease = DomainLease::acquire(state.redis.clone(), domain, 30).await?;
    Ok(Arc::new(PrincipalCommitAuthorisation::new(
        Arc::new(lease),
        state.services.principal_authority.clone(),
        request.clone().into(),
    )))
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn import_site_update_denies_postimage_and_preimage_escape() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = site_only_manifest(&suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let (_, role, context) = restricted_import_context(&state, &broad_import_grants()).await?;
    run_site_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let site = binding_local_id(&state.db_pool, provider, "dcim.sites", "1").await?;

    let mut sites = mock.records("dcim.sites").await;
    sites[0]["status"] = json!({"value": "planned", "label": "Planned"});
    mock.replace_records("dcim.sites", sites).await;
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.site", "status": "planned"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let result = run_site_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let status: String = sqlx::query_scalar("SELECT status FROM dcim_site WHERE id=$1")
        .bind(site)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(status, "active");

    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.site", "status": "active"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let result = run_site_pull_as(&state, &mock, provider, &reference, context).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let status: String = sqlx::query_scalar("SELECT status FROM dcim_site WHERE id=$1")
        .bind(site)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(status, "active");
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn import_final_replay_rejects_update_revoked_during_apply() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = std::sync::Arc::new(build_test_app_state().await?);
    let suffix = unique_suffix();
    let manifest = site_only_manifest(&suffix)?;
    let mock = std::sync::Arc::new(spawn_mock_manifest(&manifest, suffix).await?);
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let (_, role, context) = restricted_import_context(&state, &broad_import_grants()).await?;
    run_site_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let site = binding_local_id(&state.db_pool, provider, "dcim.sites", "1").await?;
    let before_bindings = binding_count(&state.db_pool, provider).await?;
    let before_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id=$1")
        .bind(site)
        .fetch_one(&state.db_pool)
        .await?;

    let mut sites = mock.records("dcim.sites").await;
    let changed_name = format!("Changed Site-{}", unique_suffix());
    sites[0]["name"] = Value::String(changed_name);
    mock.replace_records("dcim.sites", sites).await;

    let update_policy: Uuid = sqlx::query_scalar(
        "SELECT id FROM rbac_policy WHERE subjects @> $1 AND actions @> '[\"UPDATE\"]'::jsonb AND effect='allow' LIMIT 1",
    )
    .bind(json!([format!("role:{role}")]))
    .fetch_one(&state.db_pool)
    .await?;

    let blocker_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&common::database_url())
        .await?;
    let mut blocker = blocker_pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("SELECT id FROM dcim_site WHERE id=$1 FOR UPDATE")
        .bind(site)
        .execute(&mut *blocker)
        .await?;
    let state_for_run = std::sync::Arc::clone(&state);
    let mock_for_run = std::sync::Arc::clone(&mock);
    let reference_for_run = reference.clone();
    let run = tokio::spawn(async move {
        run_site_pull_as(
            &state_for_run,
            &mock_for_run,
            provider,
            &reference_for_run,
            context,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity a \
                 WHERE a.datname=current_database() AND a.wait_event_type='Lock' \
                   AND $1=ANY(pg_blocking_pids(a.pid)))",
            )
            .bind(pid)
            .fetch_one(&mut *blocker)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    sqlx::query("DELETE FROM rbac_policy WHERE id=$1")
        .bind(update_policy)
        .execute(&mut *blocker)
        .await?;
    bump_import_policy_cache().await?;
    blocker.commit().await?;
    let result = tokio::time::timeout(Duration::from_secs(30), run)
        .await?
        .expect("pull task must not panic");
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    assert_eq!(
        binding_count(&state.db_pool, provider).await?,
        before_bindings
    );
    let after_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id=$1")
        .bind(site)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(after_name, before_name);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL, Redis and a loopback NetBox fixture"]
async fn source_site_pull_refuses_open_policy_write_without_completion_receipt() -> TestResult {
    use piping_backend::contexts::sync::application::CommitPrincipal;
    use piping_backend::contexts::sync::application::inventory_pull::InventoryPullError;

    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let manifest = generation_site_manifest(&state, &suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let source = state
        .repositories
        .sync_providers
        .get_by_id(provider)
        .await?
        .ok_or("provider row missing")?;
    let principal: Uuid =
        sqlx::query_scalar("SELECT service_principal_id FROM sync_provider WHERE id=$1")
            .bind(provider)
            .fetch_one(&state.db_pool)
            .await?;
    let runner = build_inventory_pull_runner(&state, &source).await?;
    let repository = SqlxPullScheduleRepository::new(state.db_pool.clone());
    let now = repository.database_now().await?;
    let first_due = now - chrono::Duration::minutes(2);
    let second_due = now - chrono::Duration::minutes(1);
    let schedule = sqlx::query_as::<_, PullSchedule>(
        "INSERT INTO sync_pull_schedule (id, provider_id, mapping_logical_id, mapping_version_id, \
         service_principal_id, cron_expression, timezone, next_run_at) \
         VALUES ($1,$2,$3,$4,$5,'* * * * *','UTC',$6) RETURNING *",
    )
    .bind(Uuid::now_v7())
    .bind(provider)
    .bind(reference.logical_id)
    .bind(reference.version_id)
    .bind(principal)
    .bind(first_due)
    .fetch_one(&state.db_pool)
    .await?;
    let mut occurrences = Vec::new();
    for (due, next) in [
        (first_due, second_due),
        (second_due, now + chrono::Duration::minutes(1)),
    ] {
        let lease_id = Uuid::now_v7();
        assert!(
            repository
                .claim_due(schedule.id, due, Some(next), lease_id, 60)
                .await?
                .is_some()
        );
        occurrences.push(Arc::new(PullOccurrenceLease {
            repository: repository.clone(),
            schedule_id: schedule.id,
            scheduled_for: due,
            lease_id,
            ttl_seconds: 60,
        }));
    }
    let wire = reference.to_wire();
    let principal_for_run = || CommitPrincipal::InventorySource {
        service_principal_id: principal,
        domain_id: source.domain_id,
    };
    let committed = runner
        .run_scheduled(provider, &wire, principal_for_run(), occurrences.remove(0))
        .await?;
    assert_eq!(committed.status, SyncStatus::Completed);
    let receipt_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event WHERE target_type='sync_job' AND target_id=$1 \
         AND event_type='sync.pull.completed' AND actor_kind='service_principal' \
         AND actor_service_principal_id=$2 AND metadata->'audit_context'->>'outcome'='succeeded'",
    )
    .bind(committed.id)
    .bind(principal)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(receipt_count, 1);
    let site = binding_local_id(&state.db_pool, source.domain_id, "dcim.sites", "1").await?;
    let original_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id=$1")
        .bind(site)
        .fetch_one(&state.db_pool)
        .await?;
    let mut sites = mock.records("dcim.sites").await;
    sites[0]["name"] = json!(format!("Changed Site-{}", unique_suffix()));
    mock.replace_records("dcim.sites", sites).await;

    let admin_pool = common::build_test_db_pool().await?;
    let mut admin = admin_pool.begin().await?;
    sqlx::query(
        "INSERT INTO rbac_policy (id,name,effect,actions,resource_types,constraints,subjects,resources,enabled) \
         VALUES ($1,$2,'deny',$3,$4,$5,$6,$7,true)",
    )
    .bind(Uuid::now_v7())
    .bind(format!("pip756-source-site-deny-{}", unique_suffix()))
    .bind(json!(["UPDATE"]))
    .bind(json!(["INVENTORY"]))
    .bind(json!({"attributes": {"object_type": "dcim.site"}}))
    .bind(json!([format!("service_principal:{principal}")]))
    .bind(json!(["inventory:*"]))
    .execute(&mut *admin)
    .await?;
    state
        .services
        .principal_authority
        .ensure_commit_allowed(&principal_for_run())
        .await?;
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        runner.run_scheduled(provider, &wire, principal_for_run(), occurrences.remove(0)),
    )
    .await?;
    assert!(
        matches!(
            &result,
            Err(InventoryPullError::Failed(AppError::DatabaseUnavailable(_)))
        ),
        "an open policy write must cause a retryable refusal: {result:?}"
    );
    admin.rollback().await?;

    let name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id=$1")
        .bind(site)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(name, original_name);
    assert_eq!(completed_jobs(&state.db_pool, provider).await?, 1);
    assert_eq!(failed_jobs(&state.db_pool, provider).await?, 1);
    let receipts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event a JOIN sync_job j ON a.target_id=j.id \
         WHERE j.provider_id=$1 AND a.target_type='sync_job' AND a.event_type='sync.pull.completed'",
    )
    .bind(provider)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(receipts, 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn site_pull_policy_change_blocks_commit_until_update_is_restored() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = site_only_manifest(&suffix)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let (_, role, context) = restricted_import_context(&state, &broad_import_grants()).await?;
    run_site_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let site = binding_local_id(&state.db_pool, provider, "dcim.sites", "1").await?;
    let original_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id=$1")
        .bind(site)
        .fetch_one(&state.db_pool)
        .await?;
    let mut sites = mock.records("dcim.sites").await;
    let changed_name = format!("Changed Site-{}", unique_suffix());
    sites[0]["name"] = Value::String(changed_name.clone());
    mock.replace_records("dcim.sites", sites).await;

    let completed_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_job WHERE provider_id=$1 AND status='completed'",
    )
    .bind(provider)
    .fetch_one(&state.db_pool)
    .await?;
    // Hold the ordinary policy update open while the pull reaches its commit
    // boundary. Execute is a separate policy and remains enabled throughout.
    let admin_pool = common::build_test_db_pool().await?;
    let mut admin = admin_pool.begin().await?;
    let deny_policy = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO rbac_policy (id,name,effect,actions,resource_types,constraints,subjects,resources,enabled) \
         VALUES ($1,$2,'deny',$3,$4,$5,$6,$7,true)",
    )
        .bind(deny_policy)
        .bind(format!("pip756-site-deny-{}", unique_suffix()))
        .bind(json!(["UPDATE"]))
        .bind(json!(["INVENTORY"]))
        .bind(json!({"attributes": {"object_type": "dcim.site"}}))
        .bind(json!([format!("role:{role}")]))
        .bind(json!(["inventory:*"]))
        .execute(&mut *admin)
        .await?;
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        run_site_pull_as(&state, &mock, provider, &reference, context.clone()),
    )
    .await?;
    assert!(
        matches!(&result, Err(AppError::DatabaseUnavailable(_))),
        "an open policy write must cause a retryable refusal: {result:?}"
    );
    admin.commit().await?;

    state
        .services
        .principal_authority
        .ensure_commit_allowed(&context.clone().into())
        .await?;
    let result = run_site_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let name_after_refusals: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id=$1")
        .bind(site)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(name_after_refusals, original_name);
    let completed_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_job WHERE provider_id=$1 AND status='completed'",
    )
    .bind(provider)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(completed_after, completed_before);
    sqlx::query("DELETE FROM rbac_policy WHERE id=$1")
        .bind(deny_policy)
        .execute(&state.db_pool)
        .await?;
    let completed = run_site_pull_as(&state, &mock, provider, &reference, context).await?;
    assert_eq!(completed.status, SyncStatus::Completed);
    let final_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id=$1")
        .bind(site)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(final_name, changed_name);
    Ok(())
}

/// The public import seam decides a Manufacturer row like any admitted native
/// model: collection `Execute` admission does not substitute for object
/// `Create`, an object `Create` allowance authorizes the row, and an
/// object-scoped `Update` deny leaves the stored row unchanged.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn import_manufacturer_requires_object_create_and_keeps_update_deny() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = manufacturer_only_manifest(&suffix)?;
    let slug = manufacturer_manifest_slug(&manifest)?;
    let mock = spawn_mock_manifest(&manifest, suffix).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let (_, role, context) = restricted_import_context(
        &state,
        &[
            (json!(["EXECUTE"]), json!(["inventory:*"])),
            (json!(["READ"]), json!(["inventory:*"])),
        ],
    )
    .await?;

    // Execute + Read only: the collection grant admits the job, but no object
    // Create exists, so the Manufacturer row must be refused and rolled back.
    let result =
        run_manufacturer_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    assert_eq!(binding_count(&state.db_pool, provider).await?, 0);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_manufacturer WHERE slug = $1")
        .bind(&slug)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(rows, 0, "refused manufacturer import persists no row");

    // The independent object Create allowance (the closed projection carries
    // only `object_type`) authorizes the same row.
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.manufacturer"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    run_manufacturer_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let manufacturer =
        binding_local_id(&state.db_pool, provider, "dcim.manufacturers", "1").await?;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_manufacturer WHERE slug = $1")
        .bind(&slug)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(rows, 1, "object Create allowance persists the row");

    // A broad object Update allowance first proves the update path itself is
    // admitted; then an object-scoped Update deny is the only refusal left.
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        None,
    )
    .await?;
    bump_import_policy_cache().await?;
    let mut records = mock.records("dcim.manufacturers").await;
    let allowed_name = format!("Updated Manufacturer-{}", unique_suffix());
    records[0]["name"] = Value::String(allowed_name.clone());
    mock.replace_records("dcim.manufacturers", records).await;
    run_manufacturer_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let after_allowed: String =
        sqlx::query_scalar("SELECT name FROM dcim_manufacturer WHERE id=$1")
            .bind(manufacturer)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        after_allowed, allowed_name,
        "admitted update persists the changed name"
    );

    // A changed stored row is an object Update; an object-scoped deny refuses
    // it and the previous name survives.
    let mut records = mock.records("dcim.manufacturers").await;
    let changed_name = format!("Changed Manufacturer-{}", unique_suffix());
    records[0]["name"] = Value::String(changed_name.clone());
    mock.replace_records("dcim.manufacturers", records).await;
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.manufacturer"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let result = run_manufacturer_pull_as(&state, &mock, provider, &reference, context).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let after_name: String = sqlx::query_scalar("SELECT name FROM dcim_manufacturer WHERE id=$1")
        .bind(manufacturer)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(
        after_name, after_allowed,
        "denied update keeps the previously stored name"
    );
    assert_ne!(after_name, changed_name);
    Ok(())
}

/// The public import seam decides a Platform row like any admitted native model:
/// collection `Execute` admission does not substitute for object `Create`, the
/// actual source manufacturer reference needs its own `Read`, an object `Update`
/// deny preserves the stored row, and both public commit paths share this hook.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn import_platform_requires_object_create_and_manufacturer_read() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = platform_only_manifest(&suffix)?;
    let slug = platform_manifest_slug(&manifest)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;

    // The source manufacturer id 1 is a native prerequisite, bound locally so
    // this fixture exercises Platform admission, not Manufacturer admission.
    let manufacturer_id = Uuid::now_v7();
    let manufacturer_name = format!("synthetic-manufacturer-{suffix}");
    sqlx::query(
        "INSERT INTO dcim_manufacturer (id, name, slug, description, comments, custom_field_data) \
         VALUES ($1, $2, $2, '', '', '{}'::jsonb)",
    )
    .bind(manufacturer_id)
    .bind(&manufacturer_name)
    .execute(&state.db_pool)
    .await?;
    bind_captured_prerequisite(
        &state.db_pool,
        provider,
        InventoryEntity::Manufacturer,
        &json!(1),
        manufacturer_id,
    )
    .await?;

    let (_, role, context) = restricted_import_context(
        &state,
        &[
            (json!(["EXECUTE"]), json!(["inventory:*"])),
            (json!(["READ"]), json!(["inventory:*"])),
        ],
    )
    .await?;

    // Execute + Read only: the collection grant admits the job, but no object
    // Create exists, so the Platform row must be refused and rolled back.
    let result = run_platform_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let platform_bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_binding \
         WHERE domain_id = $1 AND source_entity = 'dcim.platforms'",
    )
    .bind(provider)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(platform_bindings, 0, "refused import binds no platform");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_platform WHERE slug = $1")
        .bind(&slug)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(rows, 0, "refused platform import persists no row");

    // The independent object Create allowance (the closed projection carries
    // only `object_type`) authorizes the same row; the attached manufacturer is
    // readable under the broad Read grant.
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.platform"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    run_platform_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let platform = binding_local_id(&state.db_pool, provider, "dcim.platforms", "1").await?;
    let stored_manufacturer: Option<Uuid> =
        sqlx::query_scalar("SELECT manufacturer_id FROM dcim_platform WHERE id = $1")
            .bind(platform)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        stored_manufacturer,
        Some(manufacturer_id),
        "the actual source manufacturer reference is attached"
    );

    // A second source platform newly attaches the same manufacturer while its
    // Read is denied: the reference decision refuses the run.
    let second_name = format!("synthetic-platform-second-{suffix}");
    let mut platforms = mock.records("dcim.platforms").await;
    platforms.push(json!({
        "id": 2,
        "name": second_name,
        "slug": second_name,
        "description": "",
        "comments": "",
        "manufacturer": {"id": 1},
        "tags": []
    }));
    mock.replace_records("dcim.platforms", platforms).await;
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["READ"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.manufacturer"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let result = run_platform_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let second_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_platform WHERE slug = $1")
        .bind(&second_name)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(
        second_rows, 0,
        "a denied manufacturer reference persists no platform"
    );
    let first_name: String = sqlx::query_scalar("SELECT name FROM dcim_platform WHERE id = $1")
        .bind(platform)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(
        first_name, slug,
        "the unchanged prior platform keeps its name"
    );

    // An object-scoped Update deny preserves the prior platform.
    let mut platforms = mock.records("dcim.platforms").await;
    platforms.truncate(1);
    let changed_name = format!("Changed Platform-{suffix}");
    platforms[0]["name"] = Value::String(changed_name.clone());
    mock.replace_records("dcim.platforms", platforms).await;
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.platform"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let result = run_platform_pull_as(&state, &mock, provider, &reference, context).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let after_name: String = sqlx::query_scalar("SELECT name FROM dcim_platform WHERE id = $1")
        .bind(platform)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(
        after_name, first_name,
        "denied update keeps the previously stored name"
    );
    assert_ne!(after_name, changed_name);
    Ok(())
}

/// The public import seam decides a Device Role row like any admitted native
/// model: collection `Execute` admission does not substitute for object
/// `Create`, an object `Update` deny preserves the stored row, a changed
/// self-`parent` reference needs its own object `Read`, and the unsupported
/// `config_template` reference fails the run closed instead of being dropped —
/// the REST payload carries no outbound reference, so none of this is visible
/// there.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn import_device_role_requires_object_create_and_fails_closed_on_unsupported_reference()
-> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = device_role_only_manifest(&suffix)?;
    let slug = device_role_manifest_slug(&manifest)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    let (_, role, context) = restricted_import_context(
        &state,
        &[
            (json!(["EXECUTE"]), json!(["inventory:*"])),
            (json!(["READ"]), json!(["inventory:*"])),
        ],
    )
    .await?;

    // Execute + Read only: the collection grant admits the job, but no object
    // Create exists, so the Device Role row must be refused and rolled back.
    let result =
        run_device_role_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let role_bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_binding \
         WHERE domain_id = $1 AND source_entity = 'dcim.device-roles'",
    )
    .bind(provider)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(role_bindings, 0, "refused import binds no device role");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicerole WHERE slug = $1")
        .bind(&slug)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(rows, 0, "refused device role import persists no row");

    // The independent object Create allowance (the closed projection carries
    // only `object_type`) authorizes the same row.
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.devicerole"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    run_device_role_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let device_role = binding_local_id(&state.db_pool, provider, "dcim.device-roles", "1").await?;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicerole WHERE slug = $1")
        .bind(&slug)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(rows, 1, "object Create allowance persists the row");

    // A broad object Update allowance first proves the update path itself is
    // admitted; the typed denials below are then the only refusal left.
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        None,
    )
    .await?;
    bump_import_policy_cache().await?;
    let mut records = mock.records("dcim.device-roles").await;
    let allowed_name = format!("Updated Device Role-{}", unique_suffix());
    records[0]["name"] = Value::String(allowed_name.clone());
    mock.replace_records("dcim.device-roles", records).await;
    run_device_role_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let after_allowed: String = sqlx::query_scalar("SELECT name FROM dcim_devicerole WHERE id=$1")
        .bind(device_role)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(
        after_allowed, allowed_name,
        "admitted update persists the changed name"
    );

    // A second source row attaches the first role as its `parent`. The parent is
    // a real Device Role reference, so its own object Read is required even
    // though the collection Read grant exists.
    let parented_name = format!("Parented Role-{}", unique_suffix());
    let parented_slug = format!("parented-role-{}", unique_suffix());
    let mut records = mock.records("dcim.device-roles").await;
    records.push(json!({
        "id": 2,
        "name": parented_name,
        "slug": parented_slug,
        "color": "8f8f8f",
        "vm_role": false,
        "description": "",
        "comments": "",
        "parent": {"id": 1},
        "tags": []
    }));
    mock.replace_records("dcim.device-roles", records).await;
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["READ"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.devicerole"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let result =
        run_device_role_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let parented_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_devicerole WHERE slug = $1")
            .bind(&parented_slug)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        parented_rows, 0,
        "a denied parent reference persists no device role"
    );
    let after_parented: String = sqlx::query_scalar("SELECT name FROM dcim_devicerole WHERE id=$1")
        .bind(device_role)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(
        after_parented, allowed_name,
        "the unchanged prior role keeps its name"
    );

    // `config_template` targets a table outside the approved source graph: a
    // populated value is recorded and cannot be resolved, so the run fails
    // closed instead of leaving the column unset.
    let unsupported_slug = format!("config-template-role-{}", unique_suffix());
    let mut records = mock.records("dcim.device-roles").await;
    records.truncate(1);
    records.push(json!({
        "id": 3,
        "name": format!("Config Template Role-{}", unique_suffix()),
        "slug": unsupported_slug,
        "color": "8f8f8f",
        "vm_role": false,
        "description": "",
        "comments": "",
        "config_template": {"id": 1},
        "tags": []
    }));
    mock.replace_records("dcim.device-roles", records).await;
    let result =
        run_device_role_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    let message = match &result {
        Err(AppError::Validation(message)) => message.clone(),
        other => {
            return Err(format!(
                "unsupported config-template reference must fail closed, got {other:?}"
            )
            .into());
        }
    };
    // The populated out-of-scope reference is a preflight blocker for this row,
    // never a silently unset column.
    assert!(
        message.contains("inventory_preflight:target_graph_blocked")
            && message.contains("\"field_path\":\"config_template\"")
            && message.contains("\"code\":\"field_unsupported\""),
        "unexpected preflight refusal: {message}"
    );
    let unsupported_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_devicerole WHERE slug = $1")
            .bind(&unsupported_slug)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        unsupported_rows, 0,
        "an unresolvable config-template reference persists no device role"
    );
    let stored_config_template: Option<Uuid> =
        sqlx::query_scalar("SELECT config_template_id FROM dcim_devicerole WHERE id=$1")
            .bind(device_role)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        stored_config_template, None,
        "the refused row never writes a config-template id"
    );

    // An object-scoped Update deny preserves the prior role.
    let mut records = mock.records("dcim.device-roles").await;
    records.truncate(1);
    let changed_name = format!("Changed Device Role-{}", unique_suffix());
    records[0]["name"] = Value::String(changed_name.clone());
    mock.replace_records("dcim.device-roles", records).await;
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.devicerole"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let result = run_device_role_pull_as(&state, &mock, provider, &reference, context).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let after_denied: String = sqlx::query_scalar("SELECT name FROM dcim_devicerole WHERE id=$1")
        .bind(device_role)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(
        after_denied, allowed_name,
        "denied update keeps the previously stored name"
    );
    assert_ne!(after_denied, changed_name);
    Ok(())
}

/// The public import seam decides a Device Type row like any admitted native
/// model: collection `Execute` admission does not substitute for object
/// `Create`, the actually attached manufacturer needs its own object `Read`,
/// and an object `Update` deny preserves the stored row.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn import_device_type_requires_object_create_and_manufacturer_read() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = device_type_only_manifest(&suffix)?;
    let slug = device_type_manifest_slug(&manifest)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;

    // The source manufacturers are native prerequisites, bound locally so this
    // fixture exercises Device Type admission, not Manufacturer admission.
    let manufacturer_id = Uuid::now_v7();
    let manufacturer_name = format!("synthetic-manufacturer-{suffix}");
    sqlx::query(
        "INSERT INTO dcim_manufacturer (id, name, slug, description, comments, custom_field_data) \
         VALUES ($1, $2, $2, '', '', '{}'::jsonb)",
    )
    .bind(manufacturer_id)
    .bind(&manufacturer_name)
    .execute(&state.db_pool)
    .await?;
    bind_captured_prerequisite(
        &state.db_pool,
        provider,
        InventoryEntity::Manufacturer,
        &json!(1),
        manufacturer_id,
    )
    .await?;
    let second_manufacturer_id = Uuid::now_v7();
    let second_manufacturer_name = format!("synthetic-manufacturer-2-{suffix}");
    sqlx::query(
        "INSERT INTO dcim_manufacturer (id, name, slug, description, comments, custom_field_data) \
         VALUES ($1, $2, $2, '', '', '{}'::jsonb)",
    )
    .bind(second_manufacturer_id)
    .bind(&second_manufacturer_name)
    .execute(&state.db_pool)
    .await?;
    bind_captured_prerequisite(
        &state.db_pool,
        provider,
        InventoryEntity::Manufacturer,
        &json!(2),
        second_manufacturer_id,
    )
    .await?;

    let (_, role, context) = restricted_import_context(
        &state,
        &[
            (json!(["EXECUTE"]), json!(["inventory:*"])),
            (json!(["READ"]), json!(["inventory:*"])),
        ],
    )
    .await?;

    // Execute + Read only: the collection grant admits the job, but no object
    // Create exists, so the Device Type row must be refused and rolled back.
    let result =
        run_device_type_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let type_bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_binding \
         WHERE domain_id = $1 AND source_entity = 'dcim.device-types'",
    )
    .bind(provider)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(type_bindings, 0, "refused import binds no device type");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicetype WHERE slug = $1")
        .bind(&slug)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(rows, 0, "refused device type import persists no row");

    // The independent object Create allowance (the closed projection carries
    // only `object_type`) authorizes the same row; the attached manufacturer is
    // readable under the broad Read grant.
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.devicetype"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    run_device_type_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let device_type = binding_local_id(&state.db_pool, provider, "dcim.device-types", "1").await?;
    let stored_manufacturer: Uuid =
        sqlx::query_scalar("SELECT manufacturer_id FROM dcim_devicetype WHERE id = $1")
            .bind(device_type)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        stored_manufacturer, manufacturer_id,
        "the actual source manufacturer reference is attached"
    );
    let stored_model: String =
        sqlx::query_scalar("SELECT model FROM dcim_devicetype WHERE id = $1")
            .bind(device_type)
            .fetch_one(&state.db_pool)
            .await?;

    // A second source device type newly attaches the other manufacturer while
    // its Read is denied: the reference decision refuses the run.
    let second_slug = format!("synthetic-device-type-second-{suffix}");
    let mut device_types = mock.records("dcim.device-types").await;
    device_types.push(json!({
        "id": 2,
        "manufacturer": {"id": 2},
        "model": "SYN-2",
        "slug": second_slug,
        "part_number": "",
        "u_height": 1.0,
        "is_full_depth": true,
        "exclude_from_utilization": false,
        "front_image": "",
        "rear_image": "",
        "comments": "",
        "description": "",
        "tags": []
    }));
    mock.replace_records("dcim.device-types", device_types)
        .await;
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["READ"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.manufacturer"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let result =
        run_device_type_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let second_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_devicetype WHERE slug = $1")
            .bind(&second_slug)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        second_rows, 0,
        "a denied manufacturer reference persists no device type"
    );
    let unchanged_model: String =
        sqlx::query_scalar("SELECT model FROM dcim_devicetype WHERE id = $1")
            .bind(device_type)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        unchanged_model, stored_model,
        "the unchanged prior device type keeps its model"
    );

    // An object-scoped Update deny preserves the prior device type. The stored
    // manufacturer is unchanged, so the active manufacturer Read deny above is
    // not a second reason to refuse this run.
    let mut device_types = mock.records("dcim.device-types").await;
    device_types.truncate(1);
    let changed_model = format!("Changed Device Type {suffix}");
    device_types[0]["model"] = Value::String(changed_model.clone());
    mock.replace_records("dcim.device-types", device_types)
        .await;
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.devicetype"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let result = run_device_type_pull_as(&state, &mock, provider, &reference, context).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let after_denied: String =
        sqlx::query_scalar("SELECT model FROM dcim_devicetype WHERE id = $1")
            .bind(device_type)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        after_denied, stored_model,
        "denied update keeps the previously stored model"
    );
    assert_ne!(after_denied, changed_model);
    Ok(())
}

/// A rack-only manifest: one synthetic source rack whose required site is bound
/// locally. `role`/`rack_type` stay null because this source intake cannot
/// resolve those numeric references (see the unsupported-reference control).
fn rack_only_manifest(suffix: &str) -> Result<Value, TestError> {
    let mut manifest = synthetic_manifest(suffix)?;
    let name = format!("synthetic-rack-{suffix}");
    manifest["resources"] = json!({
        "dcim.racks": {
            "api_path": "/api/dcim/racks/",
            "records": [{
                "id": 1,
                "display": name,
                "name": name,
                "facility_id": "SYN-R01",
                "location": null,
                "group": null,
                "tenant": null,
                "status": {"value": "active", "label": "Active"},
                "role": null,
                "serial": "SN-SYN-RACK-001",
                "asset_tag": null,
                "rack_type": null,
                "form_factor": null,
                "width": {"value": 19, "label": "19 inches"},
                "u_height": 42,
                "starting_unit": 1,
                "weight": null,
                "max_weight": null,
                "weight_unit": null,
                "desc_units": false,
                "outer_width": null,
                "outer_height": null,
                "outer_depth": null,
                "outer_unit": null,
                "mounting_depth": null,
                "airflow": null,
                "cooling_capability": {"value": "air-only", "label": "Air only"},
                "cooling_capacity": 12.5,
                "description": "",
                "owner": null,
                "comments": "",
                "tags": [],
                "custom_fields": {}
            }]
        }
    });
    // The rack's site reference is source id 1, bound to a real local site below.
    manifest["resources"]["dcim.racks"]["records"][0]["site"] = json!({"id": 1});
    Ok(manifest)
}

fn rack_manifest_name(manifest: &Value) -> Result<String, TestError> {
    manifest["resources"]["dcim.racks"]["records"][0]["name"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "rack name missing".into())
}

async fn run_rack_pull_as(
    state: &AppState,
    mock: &MockNetbox,
    provider: Uuid,
    reference: &MappingRef,
    context: RequestContext,
) -> Result<SyncJob, AppError> {
    run_pull_direct_sources_as(
        state,
        mock,
        provider,
        reference,
        vec![SourceEntity::new("dcim.racks").expect("canonical rack source")],
        context,
    )
    .await
}

/// The public import seam decides a Rack row like any admitted native model:
/// collection `Execute` admission does not substitute for object `Create`, an
/// object `Create` allowance authorizes the row with its real bound site, an
/// object `Update` deny preserves the stored row, and a numeric `role` reference
/// this intake cannot resolve stays a pre-write validation refusal instead of an
/// authorization decision.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn import_rack_requires_object_create_and_keeps_update_deny() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = rack_only_manifest(&suffix)?;
    let rack_name = rack_manifest_name(&manifest)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;

    // The source site is a real local row bound to source id 1, so this fixture
    // exercises Rack admission rather than Site admission.
    let site = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_site (id, custom_field_data, name, slug, status, facility, \
         description, physical_address, shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, 'active', '', '', '', '', '')",
    )
    .bind(site)
    .bind(format!("synthetic-rack-site-{suffix}"))
    .execute(&state.db_pool)
    .await?;
    bind_captured_prerequisite(
        &state.db_pool,
        provider,
        InventoryEntity::Site,
        &json!(1),
        site,
    )
    .await?;

    let (_, role, context) = restricted_import_context(
        &state,
        &[
            (json!(["EXECUTE"]), json!(["inventory:*"])),
            (json!(["READ"]), json!(["inventory:*"])),
        ],
    )
    .await?;

    // Execute + Read only: the collection grant admits the job, but no object
    // Create exists, so the Rack row must be refused before any write. The Site
    // prerequisite binding this fixture seeded is preserved: the invariant is the
    // unchanged provider-wide count plus zero Rack bindings and zero Rack rows.
    let baseline_bindings = binding_count(&state.db_pool, provider).await?;
    let result = run_rack_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    assert_eq!(
        binding_count(&state.db_pool, provider).await?,
        baseline_bindings,
        "a refused rack import adds or removes no binding"
    );
    let rack_bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_binding \
         WHERE domain_id = $1 AND source_entity = 'dcim.racks'",
    )
    .bind(provider)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(rack_bindings, 0, "refused import binds no rack");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rack WHERE name = $1")
        .bind(&rack_name)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(rows, 0, "refused rack import persists no row");

    // The independent object Create allowance authorizes the row; its actual
    // site reference is read under the broad Read grant.
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.rack"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    run_rack_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let rack = binding_local_id(&state.db_pool, provider, "dcim.racks", "1").await?;
    let stored: (String, Uuid, Option<String>) =
        sqlx::query_as("SELECT name, site_id, cooling_capability FROM dcim_rack WHERE id = $1")
            .bind(rack)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(stored.0, rack_name);
    assert_eq!(stored.1, site, "the source site reference is attached");
    assert_eq!(stored.2.as_deref(), Some("air-only"));

    // A broad object Update allowance proves the update path is admitted.
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        None,
    )
    .await?;
    bump_import_policy_cache().await?;
    let mut records = mock.records("dcim.racks").await;
    let allowed_name = format!("updated-rack-{}", unique_suffix());
    records[0]["name"] = Value::String(allowed_name.clone());
    mock.replace_records("dcim.racks", records).await;
    run_rack_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let after_allowed: String = sqlx::query_scalar("SELECT name FROM dcim_rack WHERE id = $1")
        .bind(rack)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(after_allowed, allowed_name);

    // A changed stored row is an object Update; an object-scoped deny refuses it
    // and the previous name survives.
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.rack"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let mut records = mock.records("dcim.racks").await;
    let changed_name = format!("changed-rack-{}", unique_suffix());
    records[0]["name"] = Value::String(changed_name.clone());
    mock.replace_records("dcim.racks", records).await;
    let result = run_rack_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let after_denied: String = sqlx::query_scalar("SELECT name FROM dcim_rack WHERE id = $1")
        .bind(rack)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(after_denied, allowed_name);

    // An unresolvable numeric `role` (and `rack_type`) reference is refused by
    // source intake before any authorization decision or write: no catalog sync
    // identity exists for those types, so this is a validation contract, not a
    // granted reference.
    let mut records = mock.records("dcim.racks").await;
    records[0]["role"] = json!({"id": 5, "name": "unsupported-role", "slug": "unsupported-role"});
    records[0]["rack_type"] =
        json!({"id": 7, "model": "unsupported-type", "slug": "unsupported-type"});
    mock.replace_records("dcim.racks", records).await;
    let result = run_rack_pull_as(&state, &mock, provider, &reference, context).await;
    assert!(
        matches!(&result, Err(AppError::Validation(_))),
        "unsupported role/rack_type reference is a pre-write refusal: {result:?}"
    );
    let stored: (String, Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("SELECT name, role_id, rack_type_id FROM dcim_rack WHERE id = $1")
            .bind(rack)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(stored.0, allowed_name, "the refused run writes nothing");
    assert_eq!(stored.1, None);
    assert_eq!(stored.2, None);
    Ok(())
}

/// A rack-group-only manifest: one synthetic source rack group with no catalog
/// reference (owner and tags are empty).
fn rack_group_only_manifest(suffix: &str) -> Result<Value, TestError> {
    let mut manifest = synthetic_manifest(suffix)?;
    let name = format!("synthetic-rack-group-{suffix}");
    manifest["resources"] = json!({
        "dcim.rack-groups": {
            "api_path": "/api/dcim/rack-groups/",
            "records": [{
                "id": 1,
                "display": name,
                "name": name,
                "slug": name,
                "description": "",
                "comments": "",
                "owner": null,
                "tags": [],
                "custom_fields": {}
            }]
        }
    });
    Ok(manifest)
}

fn rack_group_manifest_name(manifest: &Value) -> Result<String, TestError> {
    manifest["resources"]["dcim.rack-groups"]["records"][0]["name"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "rack group name missing".into())
}

async fn run_rack_group_pull_as(
    state: &AppState,
    mock: &MockNetbox,
    provider: Uuid,
    reference: &MappingRef,
    context: RequestContext,
) -> Result<SyncJob, AppError> {
    run_pull_direct_sources_as(
        state,
        mock,
        provider,
        reference,
        vec![SourceEntity::new("dcim.rack-groups").expect("canonical rack group source")],
        context,
    )
    .await
}

/// The public import seam decides a RackGroup row like any admitted native
/// model: collection `Execute` admission does not substitute for object
/// `Create`, an object `Create` allowance authorizes the row, and an object
/// `Update` deny preserves the stored row.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn import_rack_group_requires_object_create_and_keeps_update_deny() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = rack_group_only_manifest(&suffix)?;
    let group_name = rack_group_manifest_name(&manifest)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;

    let (_, role, context) = restricted_import_context(
        &state,
        &[
            (json!(["EXECUTE"]), json!(["inventory:*"])),
            (json!(["READ"]), json!(["inventory:*"])),
        ],
    )
    .await?;

    // Execute + Read only: the collection grant admits the job, but no object
    // Create exists, so the RackGroup row must be refused before any write.
    // A rack group has no required source prerequisite, so the invariant is the
    // unchanged provider-wide count plus zero RackGroup bindings and rows.
    let baseline_bindings = binding_count(&state.db_pool, provider).await?;
    let result = run_rack_group_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    assert_eq!(
        binding_count(&state.db_pool, provider).await?,
        baseline_bindings,
        "a refused rack-group import adds or removes no binding"
    );
    let group_bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_binding \
         WHERE domain_id = $1 AND source_entity = 'dcim.rack-groups'",
    )
    .bind(provider)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(group_bindings, 0, "refused import binds no rack group");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE name = $1")
        .bind(&group_name)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(rows, 0, "refused rack-group import persists no row");

    // The independent object Create allowance authorizes the row.
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.rackgroup"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    run_rack_group_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let group = binding_local_id(&state.db_pool, provider, "dcim.rack-groups", "1").await?;
    let stored: (String, String, String) =
        sqlx::query_as("SELECT name, description, comments FROM dcim_rackgroup WHERE id = $1")
            .bind(group)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(stored.0, group_name);
    assert_eq!(stored.1, "");
    assert_eq!(stored.2, "");

    // A broad object Update allowance proves the update path is admitted.
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        None,
    )
    .await?;
    bump_import_policy_cache().await?;
    let mut records = mock.records("dcim.rack-groups").await;
    let allowed_name = format!("updated-rack-group-{}", unique_suffix());
    records[0]["name"] = Value::String(allowed_name.clone());
    mock.replace_records("dcim.rack-groups", records).await;
    run_rack_group_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let after_allowed: String = sqlx::query_scalar("SELECT name FROM dcim_rackgroup WHERE id = $1")
        .bind(group)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(after_allowed, allowed_name);

    // A changed stored row is an object Update; an object-scoped deny refuses it
    // and the previous name survives.
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.rackgroup"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let mut records = mock.records("dcim.rack-groups").await;
    let changed_name = format!("changed-rack-group-{}", unique_suffix());
    records[0]["name"] = Value::String(changed_name.clone());
    mock.replace_records("dcim.rack-groups", records).await;
    let result = run_rack_group_pull_as(&state, &mock, provider, &reference, context).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let after_denied: String = sqlx::query_scalar("SELECT name FROM dcim_rackgroup WHERE id = $1")
        .bind(group)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(after_denied, allowed_name);
    Ok(())
}

// ---------------------------------------------------------------------------
// PIP-368: Location import admission and its planned parent tree
// ---------------------------------------------------------------------------

/// One synthetic source location. `parent` is the source id of its parent row, so
/// the pull resolves the edge through the same provider-scoped binding as `site`.
fn location_record(id: u64, name: &str, parent: Option<u64>) -> Value {
    json!({
        "id": id,
        "display": name,
        "name": name,
        "slug": name,
        "description": "",
        "comments": "",
        "facility": "",
        "status": {"value": "active", "label": "Active"},
        "parent": parent.map(|parent| json!({"id": parent})),
        "site": {"id": 1},
        "tenant": null,
        "owner": null,
        "tags": [],
        "custom_fields": {}
    })
}

/// A location-only manifest: one root, one child of that root and a second root
/// that a later run reparents the child onto. All three share the bound site.
fn location_only_manifest(suffix: &str) -> Result<Value, TestError> {
    let mut manifest = synthetic_manifest(suffix)?;
    let root = format!("synthetic-location-root-{suffix}");
    let child = format!("synthetic-location-child-{suffix}");
    let other = format!("synthetic-location-other-{suffix}");
    manifest["resources"] = json!({
        "dcim.locations": {
            "api_path": "/api/dcim/locations/",
            "records": [
                location_record(1, &root, None),
                location_record(2, &child, Some(1)),
                location_record(3, &other, None)
            ]
        }
    });
    Ok(manifest)
}

/// The synthetic location names, in source id order.
fn location_manifest_names(manifest: &Value) -> Result<Vec<String>, TestError> {
    manifest["resources"]["dcim.locations"]["records"]
        .as_array()
        .ok_or("location records missing")?
        .iter()
        .map(|record| {
            record["name"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "location name missing".into())
        })
        .collect()
}

async fn run_location_pull_as(
    state: &AppState,
    mock: &MockNetbox,
    provider: Uuid,
    reference: &MappingRef,
    context: RequestContext,
) -> Result<SyncJob, AppError> {
    run_pull_direct_sources_as(
        state,
        mock,
        provider,
        reference,
        vec![SourceEntity::new("dcim.locations").expect("canonical location source")],
        context,
    )
    .await
}

async fn location_binding_count(pool: &sqlx::PgPool, provider: Uuid) -> Result<i64, TestError> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_binding \
         WHERE domain_id = $1 AND source_entity = 'dcim.locations'",
    )
    .bind(provider)
    .fetch_one(pool)
    .await?)
}

async fn location_count_by_name(pool: &sqlx::PgPool, name: &str) -> Result<i64, TestError> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_location WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

async fn location_parent(pool: &sqlx::PgPool, id: Uuid) -> Result<Option<Uuid>, TestError> {
    Ok(
        sqlx::query_scalar("SELECT parent_id FROM dcim_location WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

/// The public import seam decides a Location row like any admitted native model:
/// collection `Execute` admission is not an object `Create`, an object `Create`
/// allowance authorizes the row with its real bound site and parent, a changed
/// parent needs its own `Read` and a deny preserves the stored edge, and a planned
/// parent cycle is a pre-write refusal that leaves every row and binding alone.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn import_location_requires_object_create_and_refuses_a_parent_cycle() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = location_only_manifest(&suffix)?;
    let names = location_manifest_names(&manifest)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;

    // The source site is a real local row bound to source id 1, so this fixture
    // exercises Location admission rather than Site admission.
    let site = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_site (id, custom_field_data, name, slug, status, facility, \
         description, physical_address, shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, 'active', '', '', '', '', '')",
    )
    .bind(site)
    .bind(format!("synthetic-location-site-{suffix}"))
    .execute(&state.db_pool)
    .await?;
    bind_captured_prerequisite(
        &state.db_pool,
        provider,
        InventoryEntity::Site,
        &json!(1),
        site,
    )
    .await?;

    let (_, role, context) = restricted_import_context(
        &state,
        &[
            (json!(["EXECUTE"]), json!(["inventory:*"])),
            (json!(["READ"]), json!(["inventory:*"])),
        ],
    )
    .await?;

    // Execute + Read only: the collection grant admits the job, but no object
    // Create exists, so every Location row must be refused before any write. The
    // one Site prerequisite binding this fixture seeded stays as it was.
    let baseline_bindings = binding_count(&state.db_pool, provider).await?;
    let result = run_location_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    assert_eq!(
        binding_count(&state.db_pool, provider).await?,
        baseline_bindings,
        "a refused location import adds or removes no binding"
    );
    assert_eq!(
        location_binding_count(&state.db_pool, provider).await?,
        0,
        "refused import binds no location"
    );
    for name in &names {
        assert_eq!(
            location_count_by_name(&state.db_pool, name).await?,
            0,
            "refused location import persists no row"
        );
    }

    // The independent object Create allowance authorizes the rows; their actual
    // site and parent references are read under the broad Read grant.
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.location"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    run_location_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let root = binding_local_id(&state.db_pool, provider, "dcim.locations", "1").await?;
    let child = binding_local_id(&state.db_pool, provider, "dcim.locations", "2").await?;
    let other = binding_local_id(&state.db_pool, provider, "dcim.locations", "3").await?;
    assert_eq!(
        location_parent(&state.db_pool, child).await?,
        Some(root),
        "the imported child keeps its real bound parent"
    );
    assert_eq!(location_parent(&state.db_pool, root).await?, None);
    let stored_site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_location WHERE id = $1")
        .bind(child)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(stored_site, site, "the imported row uses the bound site");

    // A changed row is an object Update; the new parent is a reference `Read` on
    // its own persisted identity.
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "dcim.location"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let parent_deny = insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["READ"]),
        json!([format!("inventory:{other}")]),
        None,
    )
    .await?;
    bump_import_policy_cache().await?;
    let mut records = mock.records("dcim.locations").await;
    records[1]["parent"] = json!({"id": 3});
    mock.replace_records("dcim.locations", records.clone())
        .await;
    let result = run_location_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    assert_eq!(
        location_parent(&state.db_pool, child).await?,
        Some(root),
        "the refused move leaves the stored parent"
    );

    // Positive control: the same move commits once that parent is readable.
    sqlx::query("UPDATE rbac_policy SET enabled = false WHERE id = $1")
        .bind(parent_deny)
        .execute(&state.db_pool)
        .await?;
    bump_import_policy_cache().await?;
    run_location_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    assert_eq!(
        location_parent(&state.db_pool, child).await?,
        Some(other),
        "the permitted reparent commits"
    );

    // A planned parent cycle is refused before the first write: both edges of the
    // cycle are incoming rows, so the canonical dependency order rejects the batch
    // and the two committed rows keep their stored edges and bindings.
    let before_cycle_bindings = binding_count(&state.db_pool, provider).await?;
    records[0]["parent"] = json!({"id": 2});
    records[1]["parent"] = json!({"id": 1});
    mock.replace_records("dcim.locations", records).await;
    let result = run_location_pull_as(&state, &mock, provider, &reference, context).await;
    assert!(
        matches!(&result, Err(AppError::Validation(_))),
        "a planned parent cycle is a validation refusal, not a write: {result:?}"
    );
    assert_eq!(location_parent(&state.db_pool, root).await?, None);
    assert_eq!(location_parent(&state.db_pool, child).await?, Some(other));
    assert_eq!(
        binding_count(&state.db_pool, provider).await?,
        before_cycle_bindings,
        "a cycle refusal changes no binding"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// PIP-368: VRF import admission and populated route-target refusal
// ---------------------------------------------------------------------------

/// One synthetic source VRF. The scalar fields are required by the source
/// schema; `tenant` points at the bound prerequisite. Route-target fields are
/// deliberately absent: they are not local columns and a populated value is a
/// fail-closed blocker.
fn vrf_record(suffix: &str) -> Value {
    let name = format!("synthetic-vrf-{suffix}");
    json!({
        "id": 1,
        "display": name,
        "name": name,
        "rd": null,
        "enforce_unique": false,
        "description": "",
        "comments": "",
        "tenant": {"id": 1},
        "owner": null,
        "tags": [],
        "custom_fields": {}
    })
}

fn vrf_only_manifest(suffix: &str) -> Result<Value, TestError> {
    let mut manifest = synthetic_manifest(suffix)?;
    manifest["resources"] = json!({
        "ipam.vrfs": {
            "api_path": "/api/ipam/vrfs/",
            "records": [vrf_record(suffix)]
        }
    });
    Ok(manifest)
}

fn vrf_manifest_name(manifest: &Value) -> Result<String, TestError> {
    manifest["resources"]["ipam.vrfs"]["records"][0]["name"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "vrf name missing".into())
}

async fn run_vrf_pull_as(
    state: &AppState,
    mock: &MockNetbox,
    provider: Uuid,
    reference: &MappingRef,
    context: RequestContext,
) -> Result<SyncJob, AppError> {
    run_pull_direct_sources_as(
        state,
        mock,
        provider,
        reference,
        vec![SourceEntity::new("ipam.vrfs").expect("canonical vrf source")],
        context,
    )
    .await
}

/// The public import seam decides a VRF row like any admitted native model:
/// collection `Execute` admission does not substitute for object `Create`, an
/// object `Create` allowance authorizes a scalar-only row with its bound Tenant
/// reference, an object `Update` deny preserves the stored row, and a populated
/// route-target field is a mapping-validation blocker that mutates nothing.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; run with `cargo test --test integration_inventory_pull -- --ignored`"]
async fn import_vrf_requires_object_create_and_refuses_populated_targets() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let manifest = vrf_only_manifest(&suffix)?;
    let vrf_name = vrf_manifest_name(&manifest)?;
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    let provider = seed_provider_row(&state.db_pool).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;

    // The source tenant is a native prerequisite, bound locally so this fixture
    // exercises VRF admission, not Tenant admission.
    let tenant_id = Uuid::now_v7();
    let tenant_name = format!("synthetic-vrf-tenant-{suffix}");
    sqlx::query(
        "INSERT INTO tenancy_tenant \
         (id, custom_field_data, name, slug, description, comments, tags) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '', '{}')",
    )
    .bind(tenant_id)
    .bind(&tenant_name)
    .execute(&state.db_pool)
    .await?;
    bind_captured_prerequisite(
        &state.db_pool,
        provider,
        InventoryEntity::Tenant,
        &json!(1),
        tenant_id,
    )
    .await?;

    let (_, role, context) = restricted_import_context(
        &state,
        &[
            (json!(["EXECUTE"]), json!(["inventory:*"])),
            (json!(["READ"]), json!(["inventory:*"])),
        ],
    )
    .await?;

    // Execute + Read only: the collection grant admits the job, but no object
    // Create exists, so the VRF row must be refused before any write.
    let baseline_bindings = binding_count(&state.db_pool, provider).await?;
    let result = run_vrf_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    assert_eq!(
        binding_count(&state.db_pool, provider).await?,
        baseline_bindings,
        "a refused VRF import adds or removes no binding"
    );
    let vrf_bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_inventory_binding \
         WHERE domain_id = $1 AND source_entity = 'ipam.vrfs'",
    )
    .bind(provider)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(vrf_bindings, 0, "refused import binds no VRF");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vrf WHERE name = $1")
        .bind(&vrf_name)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(rows, 0, "refused VRF import persists no row");

    // The independent object Create allowance authorizes the scalar row and its
    // bound Tenant reference (readable under the broad Read grant).
    insert_import_policy(
        &state.db_pool,
        role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "ipam.vrf"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    run_vrf_pull_as(&state, &mock, provider, &reference, context.clone()).await?;
    let vrf = binding_local_id(&state.db_pool, provider, "ipam.vrfs", "1").await?;
    let stored: (String, String, String, Option<Uuid>) =
        sqlx::query_as("SELECT name, description, comments, tenant_id FROM ipam_vrf WHERE id = $1")
            .bind(vrf)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(stored.0, vrf_name);
    assert_eq!(stored.1, "");
    assert_eq!(stored.2, "");
    assert_eq!(
        stored.3,
        Some(tenant_id),
        "the actual source tenant reference is attached"
    );

    // A populated route-target field has no local mapping: it is a fail-closed
    // mapping-validation blocker, not a discarded value, and mutates nothing.
    let before_validation_bindings = binding_count(&state.db_pool, provider).await?;
    let mut records = mock.records("ipam.vrfs").await;
    records[0]["import_targets"] = json!([{"id": 1}]);
    records[0]["export_targets"] = json!([{"id": 1}]);
    records[0]["name"] = json!(format!("changed-vrf-{suffix}"));
    mock.replace_records("ipam.vrfs", records).await;
    let result = run_vrf_pull_as(&state, &mock, provider, &reference, context.clone()).await;
    let message = match &result {
        Err(AppError::Validation(message)) => message.clone(),
        other => {
            return Err(format!("populated route targets must fail closed, got {other:?}").into());
        }
    };
    assert!(
        message.contains("inventory_preflight:preparation_blocked")
            && message.contains("\"field_path\":\"import_targets\"")
            && message.contains("\"field_path\":\"export_targets\"")
            && message.contains("\"code\":\"field_unsupported\""),
        "unexpected preflight refusal: {message}"
    );
    assert_eq!(
        binding_count(&state.db_pool, provider).await?,
        before_validation_bindings,
        "a target refusal changes no binding"
    );
    let stored_name: String = sqlx::query_scalar("SELECT name FROM ipam_vrf WHERE id = $1")
        .bind(vrf)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(stored_name, vrf_name, "a target refusal mutates nothing");

    // A changed stored row is an object Update; an object-scoped deny refuses it
    // and the previous name survives.
    let mut records = mock.records("ipam.vrfs").await;
    if let Some(record) = records[0].as_object_mut() {
        record.remove("import_targets");
        record.remove("export_targets");
    }
    let denied_name = format!("denied-vrf-{suffix}");
    records[0]["name"] = json!(denied_name);
    mock.replace_records("ipam.vrfs", records).await;
    insert_import_policy(
        &state.db_pool,
        role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        Some(json!({"attributes": {"object_type": "ipam.vrf"}})),
    )
    .await?;
    bump_import_policy_cache().await?;
    let result = run_vrf_pull_as(&state, &mock, provider, &reference, context).await;
    assert!(matches!(&result, Err(AppError::Forbidden(_))), "{result:?}");
    let after_denied: String = sqlx::query_scalar("SELECT name FROM ipam_vrf WHERE id = $1")
        .bind(vrf)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(after_denied, vrf_name);
    Ok(())
}

// ---------------------------------------------------------------------------
// PIP-368: selector attachment authority inside the import transaction
// ---------------------------------------------------------------------------

const ADDRESS_GROUPS: &str = "/api/v1/inventory/address-groups";
const IP_RANGES: &str = "/api/v1/inventory/ip_ranges";

/// A bounded shape of a refused REST answer: the typed code and at most 200
/// characters of the message, never the whole body.
fn bounded_response(body: &[u8]) -> String {
    let response: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let code = response["code"].as_str().unwrap_or("<no code>");
    let message: String = response["message"]
        .as_str()
        .unwrap_or("<no message>")
        .chars()
        .take(200)
        .collect();
    format!("{code}: {message}")
}

/// The address group a pull binds and the flow record that later selects it.
struct SelectorAttachmentSource {
    state: AppState,
    mock: MockNetbox,
    provider: Uuid,
    reference: MappingRef,
    group: Uuid,
    range: Uuid,
    flow_name: String,
}

fn selector_attachment_flow(flow_name: &str, description: &str) -> Value {
    json!({
        "id":9,"url":"http://localhost/flow/9/","display":"attachment flow","name":flow_name,
        "description":description,"comments":"","application":null,"group":null,"tenant":null,
        "owner":null,"status":{"value":"enabled","label":"Enabled"},
        "inherited_status":{"value":"enabled","label":"Enabled"},"protocol":{"value":"tcp","label":"TCP"},
        "source_ports":[],"destination_ports":[],
        "sources":[{"id":7,"url":"http://localhost/alias/7/","display":"attachment alias",
                    "name":"attachment alias","description":""}],
        "destinations":[],"tags":[],"inherited_tags":[],"custom_fields":{},
        "created":null,"last_updated":null
    })
}

/// One provider-bound address group, extended through the public REST API with a
/// persisted IP range member, plus the flow record that selects that group.
///
/// A pull cannot attach an `ipam.iprange`: the admitted group members are
/// prefixes and explicit addresses, so the range member is the REST writer's row
/// and the flow's own attachment is the only new dependency the second pull
/// decides.
async fn seed_selector_attachment_source() -> Result<SelectorAttachmentSource, TestError> {
    let state = build_test_app_state().await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login(&router).await?;
    let suffix = unique_suffix();
    let mut manifest = generation_manifest(&state, &suffix)?;
    for collection in [
        "application-roles",
        "applications",
        "dataflow-groups",
        "dataflows",
        "objectalias",
    ] {
        manifest["resources"][format!("data-flows.{collection}")] = json!({"records":[]});
    }
    manifest["resources"]["data-flows.objectalias"]["records"] = json!([{
        "id":7,"url":"http://localhost/alias/7/","display":"attachment alias",
        "name":format!("attachment-alias-{suffix}"),
        "description":"","comments":"","owner":null,"tags":[],"prefixes":[],"ip_ranges":[],
        "ip_addresses":[{"id":1}],"device_tags":[],"virtual_machine_tags":[],
        "tag_matching_rule":{"value":"primary","label":"Primary IPs"}
    }]);
    let mock = spawn_mock_manifest(&manifest, suffix.clone()).await?;
    set_plugin_schema(&mock, true);
    let provider = create_provider_via_api(&router, &cookie, &mock.base_url).await?;
    invalidate_mock_schema(&state, &mock).await?;
    let reference = seed_mapping_config(
        &state.repositories.sync_mapping_configurations,
        &manifest,
        provider,
        MappingDirection::Pull,
        MappingTarget::LocalInventory,
        ConflictMode::SourceWins,
    )
    .await?;
    // The first pull binds the address group; no flow selects it yet.
    let (status, body) = post_sync_job(&router, &cookie, provider, &reference).await?;
    assert_eq!(status, StatusCode::OK, "baseline pull failed");
    assert_eq!(body["status"], "completed");
    let group = binding_local_id(&state.db_pool, provider, "data-flows.objectalias", "7").await?;
    // The accepted REST fixture sequence: create the range through the public
    // API as the authorized actor, then replace the group's member set with that
    // range. `ipam.iprange` scoping is coarse, so a range is a REST row here and
    // never a pull attachment.
    let (status, body) = request(
        &router,
        "POST",
        IP_RANGES,
        Some(
            &json!({
                "start_address": "198.51.100.40",
                "end_address": "198.51.100.43",
                "status": "active",
                "description": format!("attachment-range-{suffix}"),
            })
            .to_string(),
        ),
        Some(&cookie),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!(
            "IP range create returned {status}: {}",
            bounded_response(&body)
        )
        .into());
    }
    let created: Value = serde_json::from_slice(&body)?;
    let range = created["id"]
        .as_str()
        .ok_or("IP range create response has no id")?
        .parse::<Uuid>()?;
    let replacement = json!({
        "members": [{"object_type": "ipam.iprange", "object_id": range}],
    })
    .to_string();
    let (status, body) = request(
        &router,
        "PUT",
        &format!("{ADDRESS_GROUPS}/{group}"),
        Some(&replacement),
        Some(&cookie),
    )
    .await?;
    if status != StatusCode::OK {
        return Err(format!(
            "address group member write returned {status}: {}",
            bounded_response(&body)
        )
        .into());
    }
    let (status, body) = request(
        &router,
        "GET",
        &format!("{ADDRESS_GROUPS}/{group}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let stored: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        stored["members"].as_array().map(Vec::len),
        Some(1),
        "the range replaces the member set"
    );
    assert_eq!(stored["members"][0]["object_type"], "ipam.iprange");
    assert_eq!(stored["members"][0]["object_id"], json!(range));
    let flow_name = format!("attachment-flow-{suffix}");
    mock.replace_records(
        "data-flows.dataflows",
        vec![selector_attachment_flow(&flow_name, "")],
    )
    .await;
    Ok(SelectorAttachmentSource {
        state,
        mock,
        provider,
        reference,
        group,
        range,
        flow_name,
    })
}

async fn stored_json(pool: &sqlx::PgPool, table: &str, id: Uuid) -> Result<Value, TestError> {
    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT to_jsonb(t) FROM ");
    query.push(table).push(" t WHERE id=").push_bind(id);
    Ok(query
        .build_query_scalar()
        .fetch_one(pool)
        .await
        .map_err(|error| format!("stored row read failed: {error}"))?)
}

/// Attaching a provider-bound address group to a new flow needs the caller's own
/// READ of every IP range that group's persisted members reference, decided
/// inside the import transaction against the stored rows.
///
/// A refused attachment leaves no flow, no selector, no binding and no changed
/// group, range or provider row; the same caller with only that deny removed
/// imports the flow and stores the actual group id; and an unchanged selector is
/// not a new attachment, so the same caller still updates an unrelated scalar
/// while the range deny stands.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; source is a loopback mock"]
async fn pull_selector_attachment_requires_the_range_read() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let SelectorAttachmentSource {
        state,
        mock,
        provider,
        reference,
        group,
        range,
        flow_name,
    } = seed_selector_attachment_source().await?;
    let pool = &state.db_pool;
    let (_, role, caller) = restricted_import_context(&state, &broad_import_grants()).await?;
    let baseline_bindings = binding_count(pool, provider).await?;
    let baseline_group = stored_json(pool, "inventory_address_group", group).await?;
    let baseline_range = stored_json(pool, "ipam_iprange", range).await?;
    let baseline_provider = stored_json(pool, "sync_provider", provider).await?;
    let baseline_members: i64 =
        sqlx::query_scalar("SELECT count(*) FROM inventory_dataflow_selector WHERE group_id=$1")
            .bind(group)
            .fetch_one(pool)
            .await?;

    // Executing the import and reading the group are allowed; the range is not.
    let range_deny = insert_import_policy(
        pool,
        role,
        "deny",
        json!(["READ"]),
        json!([format!("inventory:{range}")]),
        None,
    )
    .await?;
    bump_import_policy_cache().await?;
    let refusal = generation_pull_as(&state, provider, &reference, caller.clone())
        .await
        .expect_err("the new flow attaches a range this caller cannot read");
    assert!(matches!(refusal, AppError::Forbidden(_)), "{refusal:?}");
    let flows: i64 = sqlx::query_scalar("SELECT count(*) FROM inventory_dataflow WHERE name=$1")
        .bind(&flow_name)
        .fetch_one(pool)
        .await?;
    assert_eq!(flows, 0, "a refused attachment stores no flow row");
    assert_eq!(
        binding_count(pool, provider).await?,
        baseline_bindings,
        "a refused attachment stores no binding"
    );
    assert_eq!(
        stored_json(pool, "inventory_address_group", group).await?,
        baseline_group
    );
    assert_eq!(
        stored_json(pool, "ipam_iprange", range).await?,
        baseline_range
    );
    assert_eq!(
        stored_json(pool, "sync_provider", provider).await?,
        baseline_provider
    );
    let members: i64 =
        sqlx::query_scalar("SELECT count(*) FROM inventory_dataflow_selector WHERE group_id=$1")
            .bind(group)
            .fetch_one(pool)
            .await?;
    assert_eq!(members, baseline_members);

    // The same caller, the same grants, only the range deny removed.
    sqlx::query("DELETE FROM rbac_policy WHERE id=$1")
        .bind(range_deny)
        .execute(pool)
        .await?;
    bump_import_policy_cache().await?;
    let imported = generation_pull_as(&state, provider, &reference, caller.clone()).await?;
    assert_eq!(imported.status, SyncStatus::Completed);
    let flow = binding_local_id(pool, provider, "data-flows.dataflows", "9").await?;
    let native = state
        .repositories
        .dataflows
        .get(flow)
        .await?
        .ok_or("imported flow missing")?;
    assert_eq!(native.sources.len(), 1);
    assert_eq!(
        native.sources[0].object_id,
        Some(group),
        "the selector stores the actual provider-bound group row"
    );

    // A retained selector is not a new attachment: the deny can stand while an
    // unrelated scalar still updates.
    insert_import_policy(
        pool,
        role,
        "deny",
        json!(["READ"]),
        json!([format!("inventory:{range}")]),
        None,
    )
    .await?;
    bump_import_policy_cache().await?;
    mock.replace_records(
        "data-flows.dataflows",
        vec![selector_attachment_flow(
            &flow_name,
            "changed by the source observation",
        )],
    )
    .await;
    let rerun = generation_pull_as(&state, provider, &reference, caller).await?;
    assert_eq!(rerun.status, SyncStatus::Completed);
    let description: String =
        sqlx::query_scalar("SELECT description FROM inventory_dataflow WHERE id=$1")
            .bind(flow)
            .fetch_one(pool)
            .await?;
    assert_eq!(description, "changed by the source observation");
    Ok(())
}

/// A new attachment also needs the caller's own READ of the address group row.
///
/// The range stays readable for this caller, so the refusal can only be the
/// group's own decision; removing that one deny imports the same flow.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis; source is a loopback mock"]
async fn pull_selector_attachment_requires_the_group_read() -> TestResult {
    let _guard = inventory_pull_test_lock().clone().lock_owned().await;
    let SelectorAttachmentSource {
        state,
        mock,
        provider,
        reference,
        group,
        flow_name,
        ..
    } = seed_selector_attachment_source().await?;
    let pool = &state.db_pool;
    let (_, role, caller) = restricted_import_context(&state, &broad_import_grants()).await?;
    let baseline_bindings = binding_count(pool, provider).await?;
    let baseline_group = stored_json(pool, "inventory_address_group", group).await?;

    let group_deny = insert_import_policy(
        pool,
        role,
        "deny",
        json!(["READ"]),
        json!([format!("inventory:{group}")]),
        None,
    )
    .await?;
    bump_import_policy_cache().await?;
    let refusal = generation_pull_as(&state, provider, &reference, caller.clone())
        .await
        .expect_err("attaching the group needs its own read right");
    assert!(matches!(refusal, AppError::Forbidden(_)), "{refusal:?}");
    let flows: i64 = sqlx::query_scalar("SELECT count(*) FROM inventory_dataflow WHERE name=$1")
        .bind(&flow_name)
        .fetch_one(pool)
        .await?;
    assert_eq!(flows, 0, "a refused attachment stores no flow row");
    assert_eq!(binding_count(pool, provider).await?, baseline_bindings);
    assert_eq!(
        stored_json(pool, "inventory_address_group", group).await?,
        baseline_group
    );

    sqlx::query("DELETE FROM rbac_policy WHERE id=$1")
        .bind(group_deny)
        .execute(pool)
        .await?;
    bump_import_policy_cache().await?;
    let imported = generation_pull_as(&state, provider, &reference, caller).await?;
    assert_eq!(imported.status, SyncStatus::Completed);
    let flow = binding_local_id(pool, provider, "data-flows.dataflows", "9").await?;
    let native = state
        .repositories
        .dataflows
        .get(flow)
        .await?
        .ok_or("imported flow missing")?;
    assert_eq!(native.sources[0].object_id, Some(group));
    Ok(())
}
