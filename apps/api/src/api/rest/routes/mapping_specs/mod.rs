//! HTTP handlers for canonical sync mapping configurations: immutable versions, validation, preview, reverse suggestion, sample records and the operator catalogue.
use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::permission_helpers::ensure_access;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::provider_registry::{ensure_sample_model_approved, sample_projection};
use crate::api::sync_helpers::build_netbox_sample_source;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_strings};
use piping_inventory_domain::shared::request_context::RequestContext;
use crate::contexts::sync::application::{
    MappingConfigurationDraft, MappingValidationError, ValidationSeverity,
    validate_mapping_configuration,
};
use crate::contexts::sync::domain::{
    ConflictMode, EntityMapping, FieldMapping, MappingConfiguration, MappingConfigurationStatus,
    MappingDirection, MappingTarget, Operator, Provider, ProviderType, SourceEntity, TransformDirection,
    evaluate_expression,
};
use crate::contexts::sync::infrastructure::persistence::{
    MAPPING_CONFIGURATION_COLUMNS, MappingConfigurationListFilters,
    MappingConfigurationRepository,
};
use crate::contexts::sync::infrastructure::persistence::repositories::mapping_configuration_repository::MappingConfigurationScope;
use piping_inventory_domain::errors::AppError;
use crate::integrations::netbox::NetboxRepository;

use super::sources::ensure_source_resource;

pub(crate) mod bound_preview;
mod operators;
mod transform;

use operators::{SYNC_OPERATOR_NAMES, sync_operator_response};
use transform::{
    create_draft_from_sync_payload, draft_from_mapping_config_value, entity_drafts_from_value,
    parse_mapping_configuration_id, parse_uuid, patch_draft_from_sync_payload,
    sync_mapping_configuration_response, transform_operator_name,
};

fn parse_actor_id(auth_context: &AuthContext) -> Option<Uuid> {
    auth_context.user_id
}

async fn load_provider(state: &AppState, provider_id: Uuid) -> Result<Provider, AppError> {
    let service = state.services.sync_queries.clone();
    service
        .get_provider(provider_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Provider not found".to_string()))
}

async fn readable_mapping_sources(
    state: &AppState,
    request: &RequestContext,
    scope: MappingConfigurationScope<'_>,
) -> Result<Vec<Uuid>, AppError> {
    let addresses = state
        .repositories
        .sync_mapping_configurations
        .source_addresses(scope)
        .await?;
    let mut readable = Vec::new();
    for (source_id, domain_id) in addresses {
        match ensure_source_resource(state, request, source_id, Action::Read, Some(domain_id)).await
        {
            Ok(()) => readable.push(source_id),
            Err(AppError::Forbidden(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(readable)
}

async fn read_mapping_version(
    state: &AppState,
    scope: MappingConfigurationScope<'_>,
    readable_sources: &[Uuid],
) -> Result<MappingConfiguration, AppError> {
    state
        .repositories
        .sync_mapping_configurations
        .list(
            MappingConfigurationScope {
                readable_sources: Some(readable_sources),
                ..scope
            },
            &MappingConfigurationListFilters::default(),
            None,
            1,
            0,
        )
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| AppError::NotFound("Mapping configuration version not found".into()))
}

// ---------------------------------------------------------------------------
// Canonical MappingConfiguration endpoints (immutable
// versions). The retired pre-migration `sync_mapping_spec` handler subtree
// (`/providers/{id}/mapping-specs...`, raw JSON mapping storage) is gone; the
// immutable typed configuration in `mapping_configurations` is the single
// write path.
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct MappingConfigurationResponse {
    pub logical_id: String,
    pub version_id: i32,
    pub name: String,
    pub description: Option<String>,
    pub source_provider_id: String,
    pub target: MappingTarget,
    pub status: String,
    pub direction: String,
    pub conflict_mode: String,
    pub absence_policy: crate::contexts::sync::domain::AbsencePolicy,
    pub selection: Option<crate::contexts::sync::domain::inventory_selection::PullSelection>,
    pub created_by: Option<String>,
    pub created_at: String,
    pub retired_at: Option<String>,
}

impl From<MappingConfiguration> for MappingConfigurationResponse {
    fn from(value: MappingConfiguration) -> Self {
        Self {
            logical_id: value.logical_id.to_string(),
            version_id: value.version_id,
            name: value.name,
            description: value.description,
            source_provider_id: value.source_provider_id.to_string(),
            target: value.target,
            status: value.status.as_str().to_string(),
            direction: value.direction.as_str().to_string(),
            conflict_mode: value.conflict_mode.as_str().to_string(),
            absence_policy: value.absence_policy,
            selection: value.selection,
            created_by: value.created_by.map(|id| id.to_string()),
            created_at: value.created_at.to_rfc3339(),
            retired_at: value.retired_at.map(|ts| ts.to_rfc3339()),
        }
    }
}

/// HTTP 422 body shared by every mapping-configuration write endpoint: the
/// blocking validation errors plus any non-blocking warnings.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct MappingValidationErrorResponse {
    pub errors: Vec<MappingValidationError>,
    pub warnings: Vec<MappingValidationError>,
}

/// Paginated list of sync mapping configurations.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SyncMappingConfigurationListResponse {
    pub items: Vec<SyncMappingConfigurationResponse>,
    pub total: usize,
    pub limit: i64,
    pub offset: i64,
}

/// Paginated list of mapping configurations for a provider.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct MappingConfigurationListResponse {
    pub items: Vec<MappingConfigurationResponse>,
    pub limit: i64,
    pub offset: i64,
}

/// Result of validating a sync mapping configuration draft.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ValidateMappingResultResponse {
    pub valid: bool,
    pub diagnostics: Vec<MappingValidationError>,
}

/// Suggested reverse transform for a forward mapping expression.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SuggestReverseResponse {
    #[schema(value_type = Option<Object>)]
    pub reverse_transform: Option<Value>,
    pub note: Option<String>,
}

/// Result of evaluating a mapping draft against a sample record.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PreviewMappingResultResponse {
    #[schema(value_type = Object)]
    pub result: Value,
    pub errors: Vec<PreviewError>,
    pub warnings: Vec<PreviewError>,
}

/// A representative source record for a provider model.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SampleRecordResponse {
    pub model: String,
    // The properties come from this provider model's read schema.
    #[schema(value_type = Object)]
    pub record: Value,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ListMappingConfigurationsQuery {
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
}

fn default_limit() -> i64 {
    50
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ListSyncMappingConfigurationsQuery {
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub logical_id: Option<String>,
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub sort: Option<String>,
    #[serde(default)]
    pub order: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SyncMappingConfigurationResponse {
    pub id: String,
    pub logical_id: String,
    pub name: String,
    pub version: i32,
    pub version_id: i32,
    pub is_latest: bool,
    pub provider_id: String,
    pub source_provider_id: String,
    pub target: MappingTarget,
    pub status: String,
    pub direction: String,
    pub conflict_mode: String,
    pub absence_policy: crate::contexts::sync::domain::AbsencePolicy,
    pub selection: Option<crate::contexts::sync::domain::inventory_selection::PullSelection>,
    /// A saved `concat` that cannot be edited without changing its operands uses
    /// `{ "operator": "concat", "canonical_json": "<expression>" }`. Send the
    /// string back unchanged when previewing or saving another field.
    #[schema(value_type = Vec<Object>)]
    pub entity_mappings: Vec<Value>,
    pub created_at: String,
    pub created_by: Option<String>,
    pub retired_at: Option<String>,
    pub in_flight_job_count: i64,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SyncOperatorResponse {
    pub name: String,
    pub label: String,
    pub description: String,
    pub category: String,
    pub invertibility_hint: String,
    #[schema(value_type = Object)]
    pub args_schema: Value,
    #[schema(value_type = Option<Object>)]
    pub suggested_reverse: Option<Value>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ValidateSyncMappingConfigurationRequest {
    #[schema(value_type = Vec<Object>)]
    pub entity_mappings: Vec<Value>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct SuggestReverseRequest {
    #[schema(value_type = Object)]
    pub forward_transform: Value,
    pub source_entity: String,
    pub source_field: String,
}

/// List sync mapping configurations.
#[utoipa::path(
    get,
    path = "/api/v1/sync/mapping-configurations",
    tag = "mapping-specs",
    params(
        ("provider_id" = Option<String>, Query, description = "Optional provider id scope"),
        ("logical_id" = Option<String>, Query, description = "Logical mapping configuration id"),
        ("search" = Option<String>, Query, description = "Free-text search over mapping names, descriptions and logical ids"),
        ("direction" = Option<String>, Query, description = "Comma-separated direction filter: pull,push,bidirectional"),
        ("sort" = Option<String>, Query, description = "Sort key: name, versions, direction, provider_id"),
        ("order" = Option<String>, Query, description = "Sort order: asc or desc"),
        ("limit" = Option<i64>, Query, description = "Maximum number of mapping configurations to return"),
        ("offset" = Option<i64>, Query, description = "Number of mapping configurations to skip"),
    ),
    responses(
        (status = 200, description = "Sync mapping configurations", body = SyncMappingConfigurationListResponse),
        (status = "4XX", description = "Sync mapping configuration list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sync mapping configuration list request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_sync_mapping_configurations(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<ListSyncMappingConfigurationsQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let provider_id = match query
        .provider_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) => match parse_uuid(value, "provider_id") {
            Ok(value) => Some(value),
            Err(error) => return handle_app_error(error),
        },
        None => None,
    };
    let filters = match parse_sync_mapping_configuration_filters(&query) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        MAPPING_CONFIGURATION_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let limit = query.limit.clamp(1, 500);
    let offset = query.offset.max(0);

    let logical_id = match query
        .logical_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) => match parse_uuid(value, "logical_id") {
            Ok(value) => Some(value),
            Err(error) => return handle_app_error(error),
        },
        None => None,
    };

    let scope = MappingConfigurationScope {
        provider_id,
        logical_id,
        ..Default::default()
    };
    let readable_sources = match readable_mapping_sources(&state, &request_context, scope).await {
        Ok(ids) => ids,
        Err(error) => return handle_app_error(error),
    };
    let scope = MappingConfigurationScope {
        readable_sources: Some(&readable_sources),
        ..scope
    };
    let repository = &state.repositories.sync_mapping_configurations;
    let rows = match repository
        .list(scope, &filters, sort.as_ref(), limit, offset)
        .await
    {
        Ok(rows) => rows,
        Err(error) => return handle_app_error(error),
    };
    let total = match repository.count(scope, &filters).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let total = match usize::try_from(total) {
        Ok(value) => value,
        Err(_) => {
            return handle_app_error(AppError::Internal(format!(
                "sync mapping configuration count overflowed usize: {total}"
            )));
        }
    };

    let mut items = Vec::with_capacity(rows.len());
    for configuration in rows {
        let document = match repository.document_from_configuration(configuration).await {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
        let is_latest = match repository
            .latest_readable_version(document.reference.logical_id, &readable_sources)
            .await
        {
            Ok(latest) => latest == Some(document.reference.version_id),
            Err(error) => return handle_app_error(error),
        };
        items.push(sync_mapping_configuration_response(&document, is_latest));
    }

    (
        StatusCode::OK,
        Json(json!({ "items": items, "total": total, "limit": limit, "offset": offset })),
    )
        .into_response()
}

fn parse_sync_mapping_configuration_filters(
    query: &ListSyncMappingConfigurationsQuery,
) -> Result<MappingConfigurationListFilters, AppError> {
    Ok(MappingConfigurationListFilters {
        search: query
            .search
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned),
        direction: parse_csv_strings(query.direction.as_deref()),
    })
}

/// Create a sync mapping configuration.
// dynamic request body: ad-hoc FE-sync wire envelope (provider_id + draft
// fields with operator/args transforms) normalized into a
// MappingConfigurationDraft by create_draft_from_sync_payload; no single
// concrete type mirrors it.
#[utoipa::path(
    post,
    path = "/api/v1/sync/mapping-configurations",
    tag = "mapping-specs",
    request_body = serde_json::Value,
    responses(
        (status = 201, description = "Sync mapping configuration created", body = SyncMappingConfigurationResponse),
        (status = 422, description = "Sync mapping configuration validation failed", body = MappingValidationErrorResponse),
        (status = "4XX", description = "Sync mapping configuration create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sync mapping configuration create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_sync_mapping_configuration(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<Value>,
) -> impl IntoResponse {
    let actor_id = parse_actor_id(&auth_context);
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Create,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }

    let (logical_id, draft) = match create_draft_from_sync_payload(payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let configuration = match create_new_mapping_configuration_version(
        &state,
        &request_context,
        logical_id,
        1,
        draft,
        actor_id,
    )
    .await
    {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let document = match state
        .repositories
        .sync_mapping_configurations
        .document_from_configuration(configuration)
        .await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    (
        StatusCode::CREATED,
        Json(sync_mapping_configuration_response(&document, true)),
    )
        .into_response()
}

/// Get a sync mapping configuration.
#[utoipa::path(
    get,
    path = "/api/v1/sync/mapping-configurations/{id}",
    tag = "mapping-specs",
    params(
        ("id" = String, Path, description = "Mapping configuration id formatted as '<logical_id>:<version_id>'"),
    ),
    responses(
        (status = 200, description = "Sync mapping configuration", body = SyncMappingConfigurationResponse),
        (status = 404, description = "Sync mapping configuration not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Sync mapping configuration request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sync mapping configuration request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_sync_mapping_configuration(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let (logical_id, version_id) = match parse_mapping_configuration_id(&id) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let scope = MappingConfigurationScope {
        logical_id: Some(logical_id),
        ..Default::default()
    };
    let readable_sources = match readable_mapping_sources(&state, &request_context, scope).await {
        Ok(ids) => ids,
        Err(error) => return handle_app_error(error),
    };
    let configuration = match read_mapping_version(
        &state,
        MappingConfigurationScope {
            version_id: Some(version_id),
            ..scope
        },
        &readable_sources,
    )
    .await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let repository = &state.repositories.sync_mapping_configurations;
    let document = match repository.document_from_configuration(configuration).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let is_latest = match repository
        .latest_readable_version(logical_id, &readable_sources)
        .await
    {
        Ok(latest) => latest == Some(version_id),
        Err(error) => return handle_app_error(error),
    };

    (
        StatusCode::OK,
        Json(sync_mapping_configuration_response(&document, is_latest)),
    )
        .into_response()
}

/// Update a sync mapping configuration.
// dynamic request body: ad-hoc FE-sync patch envelope normalized into a
// MappingConfigurationDraft by patch_draft_from_sync_payload; no single
// concrete type mirrors the partial-update wire shape.
#[utoipa::path(
    patch,
    path = "/api/v1/sync/mapping-configurations/{id}",
    tag = "mapping-specs",
    params(
        ("id" = String, Path, description = "Mapping configuration id formatted as '<logical_id>:<version_id>'"),
    ),
    request_body = serde_json::Value,
    responses(
        (status = 201, description = "New sync mapping configuration version created", body = SyncMappingConfigurationResponse),
        (status = 404, description = "Sync mapping configuration not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 422, description = "Sync mapping configuration validation failed", body = MappingValidationErrorResponse),
        (status = "4XX", description = "Sync mapping configuration update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sync mapping configuration update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_sync_mapping_configuration(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<Value>,
) -> impl IntoResponse {
    let actor_id = parse_actor_id(&auth_context);
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Update,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }

    let (logical_id, version_id) = match parse_mapping_configuration_id(&id) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let scope = MappingConfigurationScope {
        logical_id: Some(logical_id),
        version_id: Some(version_id),
        ..Default::default()
    };
    let readable_sources = match readable_mapping_sources(&state, &request_context, scope).await {
        Ok(ids) => ids,
        Err(error) => return handle_app_error(error),
    };
    let configuration = match read_mapping_version(&state, scope, &readable_sources).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let repository = &state.repositories.sync_mapping_configurations;
    let document = match repository.document_from_configuration(configuration).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let draft = match patch_draft_from_sync_payload(payload, &document) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let existing = match state
        .repositories
        .sync_mapping_configurations
        .list_versions_for_logical_id(logical_id)
        .await
    {
        Ok(rows) => rows,
        Err(error) => return handle_app_error(error),
    };
    let latest_version = existing
        .iter()
        .map(|configuration| configuration.version_id)
        .max()
        .unwrap_or(version_id);
    if version_id != latest_version
        && (draft.selection.is_some() || existing.iter().any(|version| version.selection.is_some()))
    {
        return handle_app_error(AppError::Conflict(
            "sync.mapping_selection_revision_conflict".into(),
        ));
    }
    let next_version = latest_version.saturating_add(1);

    let configuration = match create_new_mapping_configuration_version(
        &state,
        &request_context,
        logical_id,
        next_version,
        draft,
        actor_id,
    )
    .await
    {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let document = match repository.document_from_configuration(configuration).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    (
        StatusCode::CREATED,
        Json(sync_mapping_configuration_response(&document, true)),
    )
        .into_response()
}

/// Delete a sync mapping configuration.
#[utoipa::path(
    delete,
    path = "/api/v1/sync/mapping-configurations/{id}",
    tag = "mapping-specs",
    params(
        ("id" = String, Path, description = "Mapping configuration id formatted as '<logical_id>:<version_id>'"),
    ),
    responses(
        (status = 204, description = "Sync mapping configuration retired"),
        (status = 404, description = "Sync mapping configuration not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Sync mapping configuration delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sync mapping configuration delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_sync_mapping_configuration(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Delete,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }

    let (logical_id, version_id) = match parse_mapping_configuration_id(&id) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    match state
        .repositories
        .sync_mapping_configurations
        .retire(logical_id, version_id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Validate a sync mapping configuration.
#[utoipa::path(
    post,
    path = "/api/v1/sync/mapping-configurations/validate",
    tag = "mapping-specs",
    request_body = ValidateSyncMappingConfigurationRequest,
    responses(
        (status = 200, description = "Sync mapping validation result", body = ValidateMappingResultResponse),
        (status = "4XX", description = "Sync mapping validation request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sync mapping validation failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn validate_sync_mapping_configuration(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ValidateSyncMappingConfigurationRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }

    let entity_mappings = match entity_drafts_from_value(Value::Array(payload.entity_mappings)) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let draft = MappingConfigurationDraft {
        name: "validation".to_string(),
        description: None,
        source_provider_id: Uuid::nil(),
        target: MappingTarget::LocalInventory,
        direction: "pull".to_string(),
        conflict_mode: "source_wins".to_string(),
        absence_policy: Default::default(),
        selection: None,
        entity_mappings,
    };
    let diagnostics = validate_mapping_configuration(&draft);
    let valid = diagnostics.iter().all(|diagnostic| !diagnostic.is_error());

    (
        StatusCode::OK,
        Json(json!({ "valid": valid, "diagnostics": diagnostics })),
    )
        .into_response()
}

/// Suggest a reverse mapping configuration.
#[utoipa::path(
    post,
    path = "/api/v1/sync/mapping-configurations/suggest-reverse",
    tag = "mapping-specs",
    request_body = SuggestReverseRequest,
    responses(
        (status = 200, description = "Suggested reverse transform", body = SuggestReverseResponse),
        (status = "4XX", description = "Suggest reverse request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Suggest reverse failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn suggest_reverse_mapping_configuration(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<SuggestReverseRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }

    let Some(op_name) = transform_operator_name(&payload.forward_transform) else {
        return handle_app_error(AppError::Validation(
            "forward_transform must include an operator".to_string(),
        ));
    };
    let Some(operator) = Operator::from_name(op_name) else {
        return handle_app_error(AppError::Validation(format!(
            "unknown operator '{op_name}'"
        )));
    };

    let _source_context = (&payload.source_entity, &payload.source_field);
    let (reverse_transform, note) = if operator.invertibility_hint() {
        (
            Some(payload.forward_transform),
            Some("Operator is invertible; reuse the forward transform arguments".to_string()),
        )
    } else {
        (
            None,
            Some("Operator is not invertible; author a reverse transform manually or leave it read-only".to_string()),
        )
    };

    (
        StatusCode::OK,
        Json(json!({
            "reverse_transform": reverse_transform,
            "note": note,
        })),
    )
        .into_response()
}

/// List the operators available for mapping expressions.
#[utoipa::path(
    get,
    path = "/api/v1/sync/operators",
    tag = "mapping-specs",
    responses(
        (status = 200, description = "Sync transform operators", body = [SyncOperatorResponse]),
        (status = "4XX", description = "Sync operator request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sync operator request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_sync_operators(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }

    let operators = match SYNC_OPERATOR_NAMES
        .iter()
        .copied()
        .map(sync_operator_response)
        .collect::<Result<Vec<_>, AppError>>()
    {
        Ok(operators) => operators,
        Err(error) => return handle_app_error(error),
    };
    (StatusCode::OK, Json(operators)).into_response()
}

/// List mapping configurations.
#[utoipa::path(
    get,
    path = "/api/v1/providers/{id}/mapping-configurations",
    tag = "mapping-specs",
    params(
        ("id" = String, Path, description = "Provider id"),
        ("limit" = Option<i64>, Query, description = "Maximum number of mapping configurations to return"),
        ("offset" = Option<i64>, Query, description = "Number of mapping configurations to skip"),
    ),
    responses(
        (status = 200, description = "Mapping configurations", body = MappingConfigurationListResponse),
        (status = "4XX", description = "Mapping configuration list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Mapping configuration list request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_mapping_configurations(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(provider_id): Path<String>,
    Query(query): Query<ListMappingConfigurationsQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let provider_id = match parse_uuid(&provider_id, "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let limit = query.limit.clamp(1, 500);
    let offset = query.offset.max(0);

    let scope = MappingConfigurationScope {
        provider_id: Some(provider_id),
        ..Default::default()
    };
    let readable_sources = match readable_mapping_sources(&state, &request_context, scope).await {
        Ok(ids) => ids,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .sync_mapping_configurations
        .list(
            MappingConfigurationScope {
                readable_sources: Some(&readable_sources),
                ..scope
            },
            &MappingConfigurationListFilters::default(),
            None,
            limit,
            offset,
        )
        .await
    {
        Ok(rows) => {
            let items: Vec<MappingConfigurationResponse> = rows
                .into_iter()
                .map(MappingConfigurationResponse::from)
                .collect();
            (
                StatusCode::OK,
                Json(json!({ "items": items, "limit": limit, "offset": offset })),
            )
                .into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Create a mapping configuration for a provider.
///
/// Starts a new logical mapping at `version_id` 1.
#[utoipa::path(
    post,
    path = "/api/v1/providers/{id}/mapping-configurations",
    tag = "mapping-specs",
    params(
        ("id" = String, Path, description = "Provider id"),
    ),
    request_body = MappingConfigurationDraft,
    responses(
        (status = 201, description = "Mapping configuration created", body = MappingConfigurationResponse),
        (status = 422, description = "Mapping configuration validation failed", body = MappingValidationErrorResponse),
        (status = "4XX", description = "Mapping configuration create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Mapping configuration create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_mapping_configuration(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(provider_id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<MappingConfigurationDraft>,
) -> impl IntoResponse {
    let actor_id = parse_actor_id(&auth_context);
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Create,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }

    if let Err(error) = parse_uuid(&provider_id, "provider_id") {
        return handle_app_error(error);
    }

    let logical_id = Uuid::now_v7();
    save_new_version(
        &state,
        &request_context,
        logical_id,
        /*version_id=*/ 1,
        payload,
        actor_id,
    )
    .await
}

/// Create a new version of a mapping configuration.
///
/// Adds a version; the existing versions are kept.
#[utoipa::path(
    post,
    path = "/api/v1/providers/{id}/mapping-configurations/{logical_id}/versions",
    tag = "mapping-specs",
    params(
        ("id" = String, Path, description = "Provider id"),
        ("logical_id" = String, Path, description = "Logical mapping configuration id"),
    ),
    request_body = MappingConfigurationDraft,
    responses(
        (status = 201, description = "Mapping configuration version created", body = MappingConfigurationResponse),
        (status = 404, description = "Mapping configuration not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 422, description = "Mapping configuration validation failed", body = MappingValidationErrorResponse),
        (status = "4XX", description = "Mapping configuration version request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Mapping configuration version create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_mapping_configuration_version(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path((provider_id, logical_id)): Path<(String, String)>,
    EnvelopeJson(payload): EnvelopeJson<MappingConfigurationDraft>,
) -> impl IntoResponse {
    let actor_id = parse_actor_id(&auth_context);
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Update,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    if let Err(error) = parse_uuid(&provider_id, "provider_id") {
        return handle_app_error(error);
    }
    let logical_id = match parse_uuid(&logical_id, "logical_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let existing = match state
        .repositories
        .sync_mapping_configurations
        .list_versions_for_logical_id(logical_id)
        .await
    {
        Ok(rows) => rows,
        Err(error) => return handle_app_error(error),
    };

    if existing.is_empty() {
        return handle_app_error(AppError::NotFound(format!(
            "no mapping configuration with logical_id={logical_id}"
        )));
    }
    let next_version = existing
        .iter()
        .map(|c| c.version_id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);

    save_new_version(
        &state,
        &request_context,
        logical_id,
        next_version,
        payload,
        actor_id,
    )
    .await
}

/// Get a mapping configuration.
#[utoipa::path(
    get,
    path = "/api/v1/providers/{id}/mapping-configurations/{logical_id}/{version_id}",
    tag = "mapping-specs",
    params(
        ("id" = String, Path, description = "Provider id"),
        ("logical_id" = String, Path, description = "Logical mapping configuration id"),
        ("version_id" = i32, Path, description = "Mapping configuration version id"),
    ),
    responses(
        (status = 200, description = "Mapping configuration version", body = MappingConfigurationResponse),
        (status = 404, description = "Mapping configuration version not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Mapping configuration request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Mapping configuration request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_mapping_configuration(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path((provider_id, logical_id, version_id)): Path<(String, String, i32)>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let provider_id = match parse_uuid(&provider_id, "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let logical_id = match parse_uuid(&logical_id, "logical_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let scope = MappingConfigurationScope {
        provider_id: Some(provider_id),
        logical_id: Some(logical_id),
        version_id: Some(version_id),
        ..Default::default()
    };
    let readable_sources = match readable_mapping_sources(&state, &request_context, scope).await {
        Ok(ids) => ids,
        Err(error) => return handle_app_error(error),
    };
    match read_mapping_version(&state, scope, &readable_sources).await {
        Ok(config) => Json(MappingConfigurationResponse::from(config)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Retire a mapping configuration version.
///
/// Marks the version `retired`; the version is kept, not deleted.
#[utoipa::path(
    delete,
    path = "/api/v1/providers/{id}/mapping-configurations/{logical_id}/{version_id}",
    tag = "mapping-specs",
    params(
        ("id" = String, Path, description = "Provider id"),
        ("logical_id" = String, Path, description = "Logical mapping configuration id"),
        ("version_id" = i32, Path, description = "Mapping configuration version id"),
    ),
    responses(
        (status = 204, description = "Mapping configuration version retired"),
        (status = "4XX", description = "Mapping configuration retire request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Mapping configuration retire failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn retire_mapping_configuration(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path((provider_id, logical_id, version_id)): Path<(String, String, i32)>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Delete,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    if let Err(error) = parse_uuid(&provider_id, "provider_id") {
        return handle_app_error(error);
    }
    let logical_id = match parse_uuid(&logical_id, "logical_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    match state
        .repositories
        .sync_mapping_configurations
        .retire(logical_id, version_id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct SampleRecordQuery {
    pub model: String,
}

/// Get a sample source record for a provider model.
///
/// Reads one bounded collection page and projects the record against its live response schema.
#[utoipa::path(
    get,
    path = "/api/v1/providers/{id}/sample-record",
    tag = "mapping-specs",
    params(
        ("id" = String, Path, description = "Provider id"),
        ("model" = String, Query, description = "Provider model name"),
    ),
    responses(
        (status = 200, description = "Sample provider record", body = SampleRecordResponse),
        (status = 404, description = "No sample record found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Sample record request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sample record request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_sample_record(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth: Result<RequireAuthenticated, Response>,
    headers: HeaderMap,
    path: Result<Path<String>, Response>,
    query: Result<Query<SampleRecordQuery>, Response>,
) -> impl IntoResponse {
    let response = match (auth, path, query) {
        (Ok(RequireAuthenticated(auth_context)), Ok(Path(provider_id)), Ok(Query(query))) => {
            let request_context = build_request_context(&request_id, Some(auth_context), &headers);
            match read_sample_record(&state, &request_context, &provider_id, query).await {
                Ok(value) => Json(value).into_response(),
                Err(error) => handle_app_error(error),
            }
        }
        (Err(rejection), _, _) | (_, Err(rejection), _) | (_, _, Err(rejection)) => rejection,
    };
    ([(CACHE_CONTROL, "no-store")], response)
}

async fn read_sample_record(
    state: &AppState,
    request_context: &RequestContext,
    provider_id: &str,
    query: SampleRecordQuery,
) -> Result<SampleRecordResponse, AppError> {
    for action in [Action::Read, Action::Execute] {
        ensure_access(state, request_context, action, ResourceType::Inventory).await?;
    }
    let provider_id = parse_uuid(provider_id, "provider_id")?;
    let provider = state
        .services
        .sync_queries
        .get_provider(provider_id)
        .await?;
    let domain_id = provider.as_ref().map(|source| source.domain_id);
    for action in [Action::Read, Action::Execute] {
        ensure_source_resource(state, request_context, provider_id, action, domain_id).await?;
    }
    let provider = provider.ok_or_else(|| AppError::NotFound("Provider not found".into()))?;
    if provider.provider_type != ProviderType::Netbox {
        return Err(AppError::Validation(
            "this provider does not expose sample records".into(),
        ));
    }
    let entity = SourceEntity::new(&query.model)?;
    ensure_sample_model_approved(state, &entity)?;
    let (client, registry) = build_netbox_sample_source(state, &provider).await?;
    let projection = sample_projection(&provider, &entity, &registry)?;
    let repository = NetboxRepository::new(client, registry.clone());
    let model = entity.as_str();
    let record = repository.sample_record(model).await?.ok_or_else(|| {
        AppError::NotFound(format!("No records returned by provider for model {model}"))
    })?;
    Ok(SampleRecordResponse {
        model: model.to_string(),
        record: projection.project(record)?,
    })
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct PreviewMappingRequest {
    #[schema(value_type = Object)]
    pub mapping_config: Value,
    pub sample_record: Value,
    /// "forward" or "reverse". Defaults to "forward".
    #[serde(default = "default_direction")]
    pub direction: String,
}

fn default_direction() -> String {
    "forward".to_string()
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PreviewError {
    pub path: String,
    pub code: String,
    pub message: String,
}

/// Preview a mapping-configuration draft against a sample record.
///
/// Evaluates transforms against a caller-supplied record. This sample cannot
/// establish selection or dependency bindings for a configured source pull.
#[utoipa::path(
    post,
    path = "/api/v1/sync/mapping-configurations/preview",
    tag = "mapping-specs",
    request_body = PreviewMappingRequest,
    responses(
        (status = 200, description = "Mapping preview result", body = PreviewMappingResultResponse),
        (status = 422, description = "Mapping preview validation failed", body = MappingValidationErrorResponse),
        (status = "4XX", description = "Mapping preview request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Mapping preview failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn preview_mapping_configuration(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<PreviewMappingRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }

    let PreviewMappingRequest {
        mapping_config,
        sample_record,
        direction,
    } = payload;
    let mapping_config = match draft_from_mapping_config_value(mapping_config) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let direction = match direction.as_str() {
        "forward" => TransformDirection::Forward,
        "reverse" => TransformDirection::Reverse,
        other => {
            return handle_app_error(AppError::Validation(format!(
                "direction must be 'forward' or 'reverse', got '{other}'"
            )));
        }
    };

    let validation_diagnostics = validate_mapping_configuration(&mapping_config);
    let (validation_errors, validation_warnings): (Vec<_>, Vec<_>) = validation_diagnostics
        .into_iter()
        .partition(|d| matches!(d.severity, ValidationSeverity::Error));
    if !validation_errors.is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "errors": validation_errors,
                "warnings": validation_warnings,
            })),
        )
            .into_response();
    }

    let mut result = serde_json::Map::new();
    let mut errors: Vec<PreviewError> = Vec::new();
    let mut warnings: Vec<PreviewError> = validation_warnings
        .into_iter()
        .map(|d| PreviewError {
            path: d.path,
            code: d.code,
            message: d.message,
        })
        .collect();
    if mapping_config.selection.is_some() {
        warnings.push(PreviewError {
            path: "selection".into(),
            code: "selection_not_assessed".into(),
            message: "A sample transform preview does not assess pull selection or bindings."
                .into(),
        });
    }

    for entity in &mapping_config.entity_mappings {
        let mut entity_out = serde_json::Map::new();
        for field in &entity.field_mappings {
            let expr = match direction {
                TransformDirection::Forward => &field.forward_transform,
                TransformDirection::Reverse => match &field.reverse_transform {
                    Some(value) => value,
                    None => {
                        warnings.push(PreviewError {
                            path: format!(
                                "{}.{}.{}",
                                entity.target_entity, field.target_field, "reverse_transform"
                            ),
                            code: "reverse_null".to_string(),
                            message:
                                "reverse_transform is null; field is read-only in this direction"
                                    .to_string(),
                        });
                        continue;
                    }
                },
            };

            match evaluate_expression(expr, &sample_record, direction) {
                Ok(value) => {
                    entity_out.insert(field.target_field.clone(), value);
                }
                Err(AppError::Internal(message)) => errors.push(PreviewError {
                    path: format!("{}.{}", entity.target_entity, field.target_field),
                    code: "not_implemented".to_string(),
                    message,
                }),
                Err(other) => errors.push(PreviewError {
                    path: format!("{}.{}", entity.target_entity, field.target_field),
                    code: "evaluation_error".to_string(),
                    message: other.to_string(),
                }),
            }
        }
        result.insert(entity.target_entity.clone(), Value::Object(entity_out));
    }

    (
        StatusCode::OK,
        Json(json!({
            "result": Value::Object(result),
            "errors": errors,
            "warnings": warnings,
        })),
    )
        .into_response()
}

async fn save_new_version(
    state: &AppState,
    request: &RequestContext,
    logical_id: Uuid,
    version_id: i32,
    draft: MappingConfigurationDraft,
    actor_id: Option<Uuid>,
) -> axum::response::Response {
    match create_new_mapping_configuration_version(
        state, request, logical_id, version_id, draft, actor_id,
    )
    .await
    {
        Ok(configuration) => (
            StatusCode::CREATED,
            Json(MappingConfigurationResponse::from(configuration)),
        )
            .into_response(),
        Err(response) => *response,
    }
}

async fn create_new_mapping_configuration_version(
    state: &AppState,
    request: &RequestContext,
    logical_id: Uuid,
    version_id: i32,
    draft: MappingConfigurationDraft,
    actor_id: Option<Uuid>,
) -> Result<MappingConfiguration, Box<axum::response::Response>> {
    if draft.selection.is_some() {
        let provider = load_provider(state, draft.source_provider_id)
            .await
            .map_err(|error| Box::new(handle_app_error(error)))?;
        ensure_source_resource(
            state,
            request,
            provider.id,
            Action::Read,
            Some(provider.domain_id),
        )
        .await
        .map_err(|error| Box::new(handle_app_error(error)))?;
    }
    let validation_diagnostics = validate_mapping_configuration(&draft);
    let (validation_errors, validation_warnings): (Vec<_>, Vec<_>) = validation_diagnostics
        .into_iter()
        .partition(|d| matches!(d.severity, ValidationSeverity::Error));
    if !validation_errors.is_empty() {
        return Err(Box::new(
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "errors": validation_errors,
                    "warnings": validation_warnings,
                })),
            )
                .into_response(),
        ));
    }
    let _ = validation_warnings;

    let direction = match MappingDirection::from_wire(&draft.direction) {
        Some(value) => value,
        None => {
            return Err(Box::new(handle_app_error(AppError::Validation(format!(
                "unknown direction '{}'",
                draft.direction
            )))));
        }
    };
    let conflict_mode = match ConflictMode::from_wire(&draft.conflict_mode) {
        Some(value) => value,
        None => {
            return Err(Box::new(handle_app_error(AppError::Validation(format!(
                "unknown conflict_mode '{}'",
                draft.conflict_mode
            )))));
        }
    };

    let now = Utc::now();
    let configuration = MappingConfiguration {
        logical_id,
        version_id,
        name: draft.name,
        description: draft.description,
        source_provider_id: draft.source_provider_id,
        target: draft.target,
        status: MappingConfigurationStatus::Active,
        direction,
        conflict_mode,
        absence_policy: draft.absence_policy,
        selection: draft.selection,
        created_by: actor_id,
        created_at: now,
        retired_at: None,
    };

    let mut entity_rows: Vec<EntityMapping> = Vec::with_capacity(draft.entity_mappings.len());
    let mut field_rows: Vec<FieldMapping> = Vec::new();

    for entity in draft.entity_mappings {
        let entity_id = Uuid::now_v7();
        entity_rows.push(EntityMapping {
            id: entity_id,
            mapping_config_logical_id: logical_id,
            mapping_config_version_id: version_id,
            source_entity: entity.source_entity,
            target_entity: entity.target_entity,
            enabled: entity.enabled,
            created_at: now,
        });
        for field in entity.field_mappings {
            field_rows.push(FieldMapping {
                id: Uuid::now_v7(),
                entity_mapping_id: entity_id,
                source_field: field.source_field,
                target_field: field.target_field,
                forward_transform_json: field.forward_transform,
                reverse_transform_json: field.reverse_transform,
                round_trip_critical: field.round_trip_critical,
                created_at: now,
            });
        }
    }

    match state
        .repositories
        .sync_mapping_configurations
        .insert_new_version(&configuration, &entity_rows, &field_rows)
        .await
    {
        Ok(()) => Ok(configuration),
        Err(error) => Err(Box::new(handle_app_error(error))),
    }
}
