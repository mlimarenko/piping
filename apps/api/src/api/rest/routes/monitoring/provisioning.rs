//! Zabbix 7+ provisioning REST surface: typed policies, remote catalog,
//! preview, explicit activation/adoption, status and journal.
//!
//! Provisioning writes are admin monitoring operations. A connection-target
//! write grant is deliberately insufficient: only `Monitoring` authority may
//! enable the writer, and a writer credential is a separate named-secret usage
//! binding from the read credential.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_monitoring::application::provisioning as service;
use piping_monitoring::domain::provisioning::{PROVISIONING_SCOPE_TYPES, PolicySpec};
use piping_inventory_domain::access_control::domain::Action;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::request_context::RequestContext;

use super::{
    ensure_monitoring_config_read, ensure_monitoring_config_write,
    ensure_query_source_credential_use, validate_monitoring_scope,
};

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ProvisioningPolicyItem {
    pub id: Uuid,
    pub query_source_id: Uuid,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
    pub name: Option<String>,
    pub enabled: bool,
    pub writer_enabled: bool,
    pub spec: PolicySpec,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProvisioningPolicyRequest {
    pub query_source_id: Uuid,
    pub scope_type: String,
    #[serde(default)]
    pub scope_id: Option<Uuid>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub spec: PolicySpec,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ProvisioningPolicyListResponse {
    pub items: Vec<ProvisioningPolicyItem>,
    pub total: usize,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ProvisioningPolicyListQuery {
    pub source_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ActivatePolicyRequest {
    pub preview_revision: i64,
    pub confirm: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WriterCredentialRequest {
    #[serde(default)]
    pub secret_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct WriterCredentialResponse {
    pub query_source_id: Uuid,
    pub writer_bound: bool,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CatalogEntryItem {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CatalogResponse {
    pub query_source_id: Uuid,
    pub api_version: String,
    pub fetched_at: Option<String>,
    pub groups: Vec<CatalogEntryItem>,
    pub templates: Vec<CatalogEntryItem>,
    pub proxies: Vec<CatalogEntryItem>,
    pub proxy_groups: Vec<CatalogEntryItem>,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PreviewQuery {
    pub object_kind: String,
    pub object_id: Uuid,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ProvisioningPlanChange {
    pub action: String,
    pub target: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ProvisioningPreviewResponse {
    pub source_id: Uuid,
    pub object_kind: String,
    pub object_id: Uuid,
    pub object_name: String,
    pub has_policy: bool,
    pub writer_enabled: bool,
    pub policy_revision: Option<i64>,
    pub matched_policy_ids: Vec<Uuid>,
    #[schema(value_type = Object)]
    pub desired: Option<Value>,
    pub desired_hash: Option<String>,
    pub current_hostid: Option<String>,
    pub current_name: Option<String>,
    pub owned_by_piping: bool,
    pub can_activate: bool,
    pub activation_blockers: Vec<String>,
    pub conflicts: Vec<String>,
    pub warnings: Vec<String>,
    pub changes: Vec<ProvisioningPlanChange>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ProvisioningBindingItem {
    pub id: Uuid,
    pub query_source_id: Uuid,
    pub source_name: String,
    pub object_kind: String,
    pub object_id: Uuid,
    pub object_name: String,
    pub zabbix_hostid: Option<String>,
    pub state: String,
    pub managed: bool,
    pub revision: i64,
    pub applied_revision: Option<i64>,
    pub desired_hash: Option<String>,
    pub remote_name: Option<String>,
    pub last_error: Option<String>,
    pub last_synced_at: Option<String>,
    pub retired_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ProvisioningBindingListResponse {
    pub items: Vec<ProvisioningBindingItem>,
    pub total: usize,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct BindingListQuery {
    pub source_id: Option<Uuid>,
    #[serde(default)]
    pub include_retired: bool,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ProvisioningJournalItem {
    pub id: Uuid,
    pub binding_id: Uuid,
    pub action: String,
    pub outcome: String,
    pub revision: Option<i64>,
    pub summary: String,
    pub error_code: Option<String>,
    #[schema(value_type = Object)]
    pub details: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ProvisioningJournalListResponse {
    pub items: Vec<ProvisioningJournalItem>,
    pub total: usize,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct JournalListQuery {
    pub binding_id: Option<Uuid>,
    #[serde(default)]
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ProvisioningSummaryResponse {
    pub total: i64,
    pub active: i64,
    pub pending: i64,
    pub paused: i64,
    pub conflict: i64,
    pub uncertain: i64,
    pub error: i64,
    pub missing: i64,
    pub retired: i64,
    pub due_work: i64,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AdoptHostRequest {
    pub query_source_id: Uuid,
    pub object_kind: String,
    pub object_id: Uuid,
    pub hostid: String,
    pub confirm: bool,
}

fn validate_provisioning_scope(
    scope_type: &str,
    scope_id: Option<Uuid>,
) -> Result<String, AppError> {
    let scope = validate_monitoring_scope(scope_type, scope_id)?;
    if !PROVISIONING_SCOPE_TYPES.contains(&scope.as_str()) {
        return Err(AppError::Validation(format!(
            "scope_type must be one of: {}",
            PROVISIONING_SCOPE_TYPES.join(", ")
        )));
    }
    Ok(scope)
}

async fn ensure_policy_secret_use(
    state: &AppState,
    request_context: &RequestContext,
    spec: &PolicySpec,
) -> Result<(), AppError> {
    let mut ids = BTreeSet::new();
    for interface in spec.interfaces.iter().flatten() {
        if let Some(snmp) = &interface.snmp {
            ids.extend(
                [
                    snmp.community_secret_ref,
                    snmp.auth_passphrase_secret_ref,
                    snmp.priv_passphrase_secret_ref,
                ]
                .into_iter()
                .flatten(),
            );
        }
    }
    ids.extend(
        spec.macros
            .iter()
            .flatten()
            .filter_map(|entry| entry.secret_ref),
    );
    ids.extend(spec.tls.as_ref().and_then(|tls| tls.psk_secret_ref));
    for id in ids {
        ensure_query_source_credential_use(state, request_context, Some(id)).await?;
    }
    Ok(())
}

pub(super) async fn ensure_provisioning_writer_use(
    state: &AppState,
    request_context: &RequestContext,
    source_id: Uuid,
) -> Result<(), AppError> {
    let source = service::load_source(&state.db_pool, source_id).await?;
    ensure_query_source_credential_use(state, request_context, source.writer_secret_id).await
}

async fn authorized_rpc_source(
    state: &AppState,
    request_context: &RequestContext,
    source_id: Uuid,
    require_writer: bool,
) -> Result<service::SourceRecord, AppError> {
    let source = service::load_source(&state.db_pool, source_id).await?;
    ensure_query_source_credential_use(
        state,
        request_context,
        Some(source.rpc_secret_id(require_writer)?),
    )
    .await?;
    Ok(source)
}

fn policy_item(record: service::PolicyRecord) -> ProvisioningPolicyItem {
    ProvisioningPolicyItem {
        id: record.id,
        query_source_id: record.query_source_id,
        scope_type: record.scope_type,
        scope_id: record.scope_id,
        name: record.name,
        enabled: record.enabled,
        writer_enabled: record.writer_enabled,
        spec: record.spec,
        revision: record.revision,
        created_at: record.created_at.to_rfc3339(),
        updated_at: record.updated_at.to_rfc3339(),
    }
}

fn binding_item(record: service::BindingRecord) -> ProvisioningBindingItem {
    ProvisioningBindingItem {
        id: record.id,
        query_source_id: record.query_source_id,
        source_name: record.source_name,
        object_kind: record.object_kind,
        object_id: record.object_id,
        object_name: record.object_name,
        zabbix_hostid: record.zabbix_hostid,
        state: record.state,
        managed: record.managed,
        revision: record.revision,
        applied_revision: record.applied_revision,
        desired_hash: record.desired_hash,
        remote_name: record.remote_name,
        last_error: record.last_error,
        last_synced_at: record.last_synced_at.map(|value| value.to_rfc3339()),
        retired_at: record.retired_at.map(|value| value.to_rfc3339()),
        updated_at: record.updated_at.to_rfc3339(),
    }
}

fn journal_item(record: service::JournalRecord) -> ProvisioningJournalItem {
    ProvisioningJournalItem {
        id: record.id,
        binding_id: record.binding_id,
        action: record.action,
        outcome: record.outcome,
        revision: record.revision,
        summary: record.summary,
        error_code: record.error_code,
        details: record.details,
        created_at: record.created_at.to_rfc3339(),
    }
}

fn preview_response(value: service::PreviewResult) -> ProvisioningPreviewResponse {
    ProvisioningPreviewResponse {
        source_id: value.source_id,
        object_kind: value.object_kind,
        object_id: value.object_id,
        object_name: value.object_name,
        has_policy: value.has_policy,
        writer_enabled: value.writer_enabled,
        policy_revision: value.policy_revision,
        matched_policy_ids: value.matching_policy_ids,
        desired: value.desired,
        desired_hash: value.desired_hash,
        current_hostid: value.current_hostid,
        current_name: value.current_name,
        owned_by_piping: value.owned_by_piping,
        can_activate: value.can_activate,
        activation_blockers: value.activation_blockers,
        conflicts: value.conflicts,
        warnings: value.warnings,
        changes: value
            .changes
            .into_iter()
            .map(|change| ProvisioningPlanChange {
                action: change.action,
                target: change.target,
                detail: change.detail,
            })
            .collect(),
    }
}

/// List provisioning policies.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/zabbix/provisioning/policies",
    tag = "monitoring",
    params(ProvisioningPolicyListQuery),
    responses(
        (status = 200, description = "Provisioning policies", body = ProvisioningPolicyListResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn list_provisioning_policies(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ProvisioningPolicyListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    match service::list_policies(&state.db_pool, query.source_id).await {
        Ok(records) => {
            let items: Vec<_> = records.into_iter().map(policy_item).collect();
            (
                StatusCode::OK,
                Json(ProvisioningPolicyListResponse {
                    total: items.len(),
                    items,
                }),
            )
                .into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Create a provisioning policy. The writer stays disabled until activation.
#[utoipa::path(
    post,
    path = "/api/v1/monitoring/zabbix/provisioning/policies",
    tag = "monitoring",
    request_body = ProvisioningPolicyRequest,
    responses(
        (status = 201, description = "Policy created", body = ProvisioningPolicyItem),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn create_provisioning_policy(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ProvisioningPolicyRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Create).await
    {
        return handle_app_error(error);
    }
    let scope_type = match validate_provisioning_scope(&payload.scope_type, payload.scope_id) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = async {
        ensure_policy_secret_use(&state, &request_context, &payload.spec).await?;
        ensure_provisioning_writer_use(&state, &request_context, payload.query_source_id).await
    }
    .await
    {
        return handle_app_error(error);
    }
    let input = service::PolicyInput {
        query_source_id: payload.query_source_id,
        scope_type,
        scope_id: payload.scope_id,
        name: payload.name,
        enabled: payload.enabled,
        spec: payload.spec,
    };
    match service::create_policy(&state.db_pool, input).await {
        Ok(record) => (StatusCode::CREATED, Json(policy_item(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a provisioning policy.
#[utoipa::path(
    put,
    path = "/api/v1/monitoring/zabbix/provisioning/policies/{id}",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Policy id")),
    request_body = ProvisioningPolicyRequest,
    responses(
        (status = 200, description = "Policy updated", body = ProvisioningPolicyItem),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn update_provisioning_policy(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<ProvisioningPolicyRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Update).await
    {
        return handle_app_error(error);
    }
    let scope_type = match validate_provisioning_scope(&payload.scope_type, payload.scope_id) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = async {
        ensure_policy_secret_use(&state, &request_context, &payload.spec).await?;
        ensure_provisioning_writer_use(&state, &request_context, payload.query_source_id).await
    }
    .await
    {
        return handle_app_error(error);
    }
    let input = service::PolicyInput {
        query_source_id: payload.query_source_id,
        scope_type,
        scope_id: payload.scope_id,
        name: payload.name,
        enabled: payload.enabled,
        spec: payload.spec,
    };
    match service::update_policy(&state.db_pool, id, input).await {
        Ok(Some(record)) => (StatusCode::OK, Json(policy_item(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Policy not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a provisioning policy. Bindings and their history remain.
#[utoipa::path(
    delete,
    path = "/api/v1/monitoring/zabbix/provisioning/policies/{id}",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Policy id")),
    responses(
        (status = 204, description = "Policy deleted"),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn delete_provisioning_policy(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Delete).await
    {
        return handle_app_error(error);
    }
    match service::delete_policy(&state.db_pool, id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => handle_app_error(AppError::NotFound("Policy not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Activate the writer for a policy after a preview at the same revision.
#[utoipa::path(
    post,
    path = "/api/v1/monitoring/zabbix/provisioning/policies/{id}/activate",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Policy id")),
    request_body = ActivatePolicyRequest,
    responses(
        (status = 200, description = "Policy activated", body = ProvisioningPolicyItem),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn activate_provisioning_policy(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<ActivatePolicyRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Update).await
    {
        return handle_app_error(error);
    }
    let policy = match service::get_policy(&state.db_pool, id).await {
        Ok(Some(policy)) => policy,
        Ok(None) => return handle_app_error(AppError::NotFound("Policy not found".to_owned())),
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = async {
        ensure_policy_secret_use(&state, &request_context, &policy.spec).await?;
        authorized_rpc_source(&state, &request_context, policy.query_source_id, true).await?;
        Ok::<_, AppError>(())
    }
    .await
    {
        return handle_app_error(error);
    }
    match service::activate_policy(
        &state.db_pool,
        id,
        payload.preview_revision,
        payload.confirm,
    )
    .await
    {
        Ok(record) => (StatusCode::OK, Json(policy_item(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Read whether the separate provisioning writer credential is bound.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/zabbix/provisioning/sources/{id}/writer-credential",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Zabbix query source id")),
    responses(
        (status = 200, description = "Writer credential state", body = WriterCredentialResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn get_writer_credential(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    match service::writer_credential_bound(&state.db_pool, id).await {
        Ok(writer_bound) => (
            StatusCode::OK,
            Json(WriterCredentialResponse {
                query_source_id: id,
                writer_bound,
            }),
        )
            .into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Bind or clear the separate provisioning writer credential.
#[utoipa::path(
    put,
    path = "/api/v1/monitoring/zabbix/provisioning/sources/{id}/writer-credential",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Zabbix query source id")),
    request_body = WriterCredentialRequest,
    responses(
        (status = 200, description = "Writer credential updated", body = WriterCredentialResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn set_writer_credential(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<WriterCredentialRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Update).await
    {
        return handle_app_error(error);
    }
    if let Err(error) =
        ensure_query_source_credential_use(&state, &request_context, payload.secret_id).await
    {
        return handle_app_error(error);
    }
    match service::set_writer_credential(&state.db_pool, id, payload.secret_id).await {
        Ok(()) => (
            StatusCode::OK,
            Json(WriterCredentialResponse {
                query_source_id: id,
                writer_bound: payload.secret_id.is_some(),
            }),
        )
            .into_response(),
        Err(error) => handle_app_error(error),
    }
}

fn catalog_response(
    source_id: Uuid,
    version: String,
    fetched_at: Option<String>,
    catalog: Value,
) -> CatalogResponse {
    let entries = |key: &str| {
        catalog
            .get(key)
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        Some(CatalogEntryItem {
                            id: row.get("id")?.as_str()?.to_string(),
                            name: row
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    CatalogResponse {
        query_source_id: source_id,
        api_version: version,
        fetched_at,
        groups: entries("groups"),
        templates: entries("templates"),
        proxies: entries("proxies"),
        proxy_groups: entries("proxy_groups"),
    }
}

/// Read the cached remote catalog for a Zabbix source.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/zabbix/provisioning/sources/{id}/catalog",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Zabbix query source id")),
    responses(
        (status = 200, description = "Cached Zabbix catalog", body = CatalogResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn get_provisioning_catalog(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    match service::stored_catalog(&state.db_pool, id).await {
        Ok(Some((version, catalog, fetched_at))) => (
            StatusCode::OK,
            Json(catalog_response(
                id,
                version,
                Some(fetched_at.to_rfc3339()),
                catalog,
            )),
        )
            .into_response(),
        Ok(None) => handle_app_error(AppError::NotFound(
            "No cached catalog; refresh it first".to_string(),
        )),
        Err(error) => handle_app_error(error),
    }
}

/// Refresh the remote catalog (groups, templates, proxies, proxy groups).
#[utoipa::path(
    post,
    path = "/api/v1/monitoring/zabbix/provisioning/sources/{id}/catalog/refresh",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Zabbix query source id")),
    responses(
        (status = 200, description = "Refreshed Zabbix catalog", body = CatalogResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn refresh_provisioning_catalog(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Update).await
    {
        return handle_app_error(error);
    }
    let source = match authorized_rpc_source(&state, &request_context, id, false).await {
        Ok(source) => source,
        Err(error) => return handle_app_error(error),
    };
    match service::refresh_catalog(
        &state.db_pool,
        state.services.secret_store.as_ref(),
        &source,
    )
    .await
    {
        Ok(catalog) => (
            StatusCode::OK,
            Json(CatalogResponse {
                query_source_id: id,
                api_version: catalog.api_version,
                fetched_at: Some(chrono::Utc::now().to_rfc3339()),
                groups: catalog
                    .groups
                    .into_iter()
                    .map(|entry| CatalogEntryItem {
                        id: entry.id,
                        name: entry.name,
                    })
                    .collect(),
                templates: catalog
                    .templates
                    .into_iter()
                    .map(|entry| CatalogEntryItem {
                        id: entry.id,
                        name: entry.name,
                    })
                    .collect(),
                proxies: catalog
                    .proxies
                    .into_iter()
                    .map(|entry| CatalogEntryItem {
                        id: entry.id,
                        name: entry.name,
                    })
                    .collect(),
                proxy_groups: catalog
                    .proxy_groups
                    .into_iter()
                    .map(|entry| CatalogEntryItem {
                        id: entry.id,
                        name: entry.name,
                    })
                    .collect(),
            }),
        )
            .into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Preview the desired state and diff for one inventory object.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/zabbix/provisioning/sources/{id}/preview",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Zabbix query source id"), PreviewQuery),
    responses(
        (status = 200, description = "Provisioning preview", body = ProvisioningPreviewResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn preview_provisioning(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(query): Query<PreviewQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    let source = match authorized_rpc_source(&state, &request_context, id, false).await {
        Ok(source) => source,
        Err(error) => return handle_app_error(error),
    };
    match service::preview(
        &state.db_pool,
        state.services.secret_store.as_ref(),
        &source,
        &query.object_kind,
        query.object_id,
    )
    .await
    {
        Ok(result) => (StatusCode::OK, Json(preview_response(result))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// List provisioning bindings and their last observed state.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/zabbix/provisioning/bindings",
    tag = "monitoring",
    params(BindingListQuery),
    responses(
        (status = 200, description = "Provisioning bindings", body = ProvisioningBindingListResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn list_provisioning_bindings(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<BindingListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    match service::list_bindings(&state.db_pool, query.source_id, query.include_retired).await {
        Ok(records) => {
            let items: Vec<_> = records.into_iter().map(binding_item).collect();
            (
                StatusCode::OK,
                Json(ProvisioningBindingListResponse {
                    total: items.len(),
                    items,
                }),
            )
                .into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Provisioning journal, newest first.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/zabbix/provisioning/journal",
    tag = "monitoring",
    params(JournalListQuery),
    responses(
        (status = 200, description = "Provisioning journal", body = ProvisioningJournalListResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn list_provisioning_journal(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<JournalListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    match service::list_journal(&state.db_pool, query.binding_id, query.limit.unwrap_or(50)).await {
        Ok(records) => {
            let items: Vec<_> = records.into_iter().map(journal_item).collect();
            (
                StatusCode::OK,
                Json(ProvisioningJournalListResponse {
                    total: items.len(),
                    items,
                }),
            )
                .into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Provisioning state summary.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/zabbix/provisioning/summary",
    tag = "monitoring",
    responses(
        (status = 200, description = "Provisioning summary", body = ProvisioningSummaryResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn provisioning_summary(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    match service::summary(&state.db_pool).await {
        Ok(summary) => (
            StatusCode::OK,
            Json(ProvisioningSummaryResponse {
                total: summary.total,
                active: summary.active,
                pending: summary.pending,
                paused: summary.paused,
                conflict: summary.conflict,
                uncertain: summary.uncertain,
                error: summary.error,
                missing: summary.missing,
                retired: summary.retired,
                due_work: summary.due_work,
            }),
        )
            .into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Adopt an existing Zabbix host into Piping management after an explicit check.
#[utoipa::path(
    post,
    path = "/api/v1/monitoring/zabbix/provisioning/bindings/adopt",
    tag = "monitoring",
    request_body = AdoptHostRequest,
    responses(
        (status = 201, description = "Host adopted", body = ProvisioningBindingItem),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn adopt_provisioning_host(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<AdoptHostRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Create).await
    {
        return handle_app_error(error);
    }
    let source = match authorized_rpc_source(
        &state,
        &request_context,
        payload.query_source_id,
        true,
    )
    .await
    {
        Ok(source) => source,
        Err(error) => return handle_app_error(error),
    };
    match service::adopt_binding(
        &state.db_pool,
        state.services.secret_store.as_ref(),
        &source,
        &payload.object_kind,
        payload.object_id,
        &payload.hostid,
        payload.confirm,
    )
    .await
    {
        Ok(record) => (StatusCode::CREATED, Json(binding_item(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[derive(Debug, Clone, Copy, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BindingAction {
    Reconcile,
    Pause,
    Resume,
    Retire,
}

/// Apply one lifecycle action to a binding.
#[utoipa::path(
    post,
    path = "/api/v1/monitoring/zabbix/provisioning/bindings/{id}/{action}",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Binding id"), ("action" = String, Path, description = "reconcile, pause, resume or retire")),
    responses(
        (status = 204, description = "Action accepted"),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn provision_binding_action(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path((id, action)): Path<(Uuid, String)>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let parsed = match action.as_str() {
        "reconcile" => BindingAction::Reconcile,
        "pause" => BindingAction::Pause,
        "resume" => BindingAction::Resume,
        "retire" => BindingAction::Retire,
        _ => {
            return handle_app_error(AppError::Validation(
                "action must be reconcile, pause, resume or retire".to_string(),
            ));
        }
    };
    let required = match parsed {
        BindingAction::Reconcile | BindingAction::Resume => Action::Update,
        BindingAction::Pause => Action::Update,
        BindingAction::Retire => Action::Delete,
    };
    if let Err(error) = ensure_monitoring_config_write(&state, &request_context, required).await {
        return handle_app_error(error);
    }
    let result = match parsed {
        BindingAction::Reconcile => service::enqueue_binding(&state.db_pool, id)
            .await
            .map(|_| true),
        BindingAction::Pause => service::set_binding_state(&state.db_pool, id, "paused").await,
        BindingAction::Resume => service::set_binding_state(&state.db_pool, id, "pending").await,
        BindingAction::Retire => service::retire_binding(&state.db_pool, id).await,
    };
    match result {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => handle_app_error(AppError::NotFound("Binding not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}
