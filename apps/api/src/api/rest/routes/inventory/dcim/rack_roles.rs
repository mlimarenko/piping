//! Rack roles REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `RackRoleRepository` on `AppState`. Reads are scoped by the caller's typed
//! Inventory row predicate and every mutation is decided by the canonical
//! authorizer inside the repository's write transaction.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    InventoryReadVisibility, resolve_typed_inventory_read_decision,
};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::{build_request_context, project_inventory_delete_error};
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::derive_slug;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::rack_role_repository::{
    RACK_ROLE_COLUMNS, RACK_ROLE_CONTENT_TYPE,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    BulkCreateResult, NewRackRole, NewRackRoleCandidate, RackRoleRecord, RackRoleRepository,
    UpdateRackRole,
};
use piping_inventory_domain::shared::list_query::SortSpec;
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{
    InventoryListEnvelope, masked_custom_fields, masked_custom_fields_page, parse_required_string,
    parse_uuid, validate_subject_custom_fields,
};

/// Query parameters for rack role listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct RackRoleListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RackRoleCreatePayload {
    pub name: String,
    pub slug: Option<String>,
    pub color: Option<String>,
    pub description: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RackRoleUpdatePayload {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub color: Option<String>,
    pub description: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RackRoleBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<RackRoleCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RackRoleResponse {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub slug: String,
    pub color: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkRackRoleResponse {
    pub created: Vec<RackRoleResponse>,
    pub errors: Vec<String>,
}

fn map_rack_role(record: RackRoleRecord) -> RackRoleResponse {
    RackRoleResponse {
        id: record.id,
        external_id: record.external_id,
        name: record.name,
        slug: record.slug,
        color: record.color,
        description: record.description,
        owner_id: record.owner_id,
        tags: record.tags,
        custom_fields: record.custom_fields,
    }
}

fn resolve_slug(slug: Option<String>, name: &str) -> String {
    slug.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| derive_slug(name))
}

/// The typed Inventory row scope of one rack-role read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
async fn rack_role_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    match resolve_typed_inventory_read_decision(state, context, RACK_ROLE_CONTENT_TYPE, &[]).await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// The custom-field merge base of one rack-role write. This is a deliberate
/// metadata read without a row policy: the write itself is decided inside its
/// transaction, and a field the payload omits keeps its stored value.
async fn stored_custom_fields(
    state: &AppState,
    role_id: Uuid,
) -> Result<serde_json::Value, AppError> {
    Ok(state
        .repositories
        .rack_roles
        .get_by_id(role_id, None)
        .await?
        .and_then(|role| role.custom_fields)
        .unwrap_or_else(|| serde_json::json!({})))
}

/// Materialize one rack role's custom fields with secrets masked.
async fn mask(state: &AppState, mut role: RackRoleRecord) -> Result<RackRoleRecord, AppError> {
    let raw = role
        .custom_fields
        .take()
        .unwrap_or_else(|| serde_json::json!({}));
    role.custom_fields =
        Some(masked_custom_fields(state, RACK_ROLE_CONTENT_TYPE, role.id, &raw).await?);
    Ok(role)
}

/// Materialize a whole page of rack-role custom fields with secrets masked in
/// one batched pass, never per row.
async fn mask_page(state: &AppState, roles: &mut [RackRoleRecord]) -> Result<(), AppError> {
    if roles.is_empty() {
        return Ok(());
    }
    let entities: Vec<(Uuid, serde_json::Value)> = roles
        .iter()
        .map(|role| {
            (
                role.id,
                role.custom_fields
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({})),
            )
        })
        .collect();
    let masked = masked_custom_fields_page(state, RACK_ROLE_CONTENT_TYPE, entities).await?;
    for (role, value) in roles.iter_mut().zip(masked) {
        role.custom_fields = Some(value);
    }
    Ok(())
}

async fn create_role(
    state: &AppState,
    request_context: &RequestContext,
    payload: RackRoleCreatePayload,
) -> Result<RackRoleRecord, AppError> {
    let name = parse_required_string(&payload.name, "name")?;
    let outcome = validate_subject_custom_fields(
        state,
        RACK_ROLE_CONTENT_TYPE,
        payload.custom_fields,
        piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
            require_complete: true,
            ..Default::default()
        },
    )
    .await?;
    let new_role = NewRackRole {
        id: Uuid::now_v7(),
        slug: resolve_slug(payload.slug, &name),
        name,
        color: payload.color,
        description: payload.description,
        owner_id: None,
        custom_fields: Some(outcome.custom_field_data),
    };
    let inputs = state
        .services
        .custom_field_values
        .prepare_secret_intents(new_role.id, outcome.secret_intents)?;
    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        state,
        request_context,
    );
    state
        .repositories
        .rack_roles
        .create(&new_role, inputs, &mut access)
        .await
}

async fn update_role(
    state: &AppState,
    request_context: &RequestContext,
    role_id: Uuid,
    payload: RackRoleUpdatePayload,
) -> Result<Option<RackRoleRecord>, AppError> {
    // The payload's custom fields are merged into the stored map before the
    // write, so the merge base is captured here and re-checked under the row
    // lock: a concurrent custom-field or secret-reference write must not be
    // overwritten by this snapshot.
    let custom_fields_base = stored_custom_fields(state, role_id).await?;
    let writes_custom_fields = payload.custom_fields.is_some();
    let outcome = validate_subject_custom_fields(
        state,
        RACK_ROLE_CONTENT_TYPE,
        payload.custom_fields,
        piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
            existing_values: custom_fields_base.clone(),
            entity_id: Some(role_id),
            require_complete: true,
            ..Default::default()
        },
    )
    .await?;
    let changes = UpdateRackRole {
        name: payload.name,
        slug: payload.slug,
        color: payload.color,
        description: payload.description,
        // A payload that carries no custom fields leaves the stored column
        // untouched; only an explicit payload merges and writes it back.
        custom_fields: writes_custom_fields.then_some(outcome.custom_field_data),
        custom_fields_base: writes_custom_fields.then_some(custom_fields_base),
    };
    let inputs = state
        .services
        .custom_field_values
        .prepare_secret_intents(role_id, outcome.secret_intents)?;
    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        state,
        request_context,
    );
    state
        .repositories
        .rack_roles
        .update(role_id, &changes, inputs, &mut access)
        .await
}

/// List rack roles.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/rack_roles",
    tag = "inventory",
    params(RackRoleListQuery),
    responses(
        (status = 200, description = "Rack roles", body = InventoryListEnvelope<RackRoleResponse>),
        (status = "4XX", description = "Rack role list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Rack role list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_rack_roles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<RackRoleListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match rack_role_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        RACK_ROLE_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .rack_roles
        .list(
            query.limit,
            query.offset,
            piping_inventory_domain::shared::list_query::search_pattern(query.search.as_deref()),
            sort,
            visibility.as_ref(),
        )
        .await
    {
        Ok((mut records, total)) => {
            if let Err(error) = mask_page(&state, &mut records).await {
                return handle_app_error(error);
            }
            let items: Vec<RackRoleResponse> = records.into_iter().map(map_rack_role).collect();
            (
                StatusCode::OK,
                Json(InventoryListEnvelope {
                    items,
                    total,
                    limit: resolved_limit,
                    offset: resolved_offset,
                }),
            )
                .into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Get a rack role.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/rack_roles/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Rack role id"),
    ),
    responses(
        (status = 200, description = "Rack role", body = RackRoleResponse),
        (status = 404, description = "Rack role not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Rack role get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Rack role get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_rack_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match rack_role_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .rack_roles
        .get_by_id(id, visibility.as_ref())
        .await
    {
        Ok(Some(record)) => match mask(&state, record).await {
            Ok(record) => (StatusCode::OK, Json(map_rack_role(record))).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Rack role not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a rack role.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/rack_roles",
    tag = "inventory",
    request_body = RackRoleCreatePayload,
    responses(
        (status = 201, description = "Rack role created", body = RackRoleResponse),
        (status = "4XX", description = "Rack role create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Rack role create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_rack_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<RackRoleCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    match create_role(&state, &request_context, payload).await {
        Ok(record) => match mask(&state, record).await {
            Ok(record) => (StatusCode::CREATED, Json(map_rack_role(record))).into_response(),
            Err(error) => handle_app_error(error),
        },
        Err(error) => handle_app_error(error),
    }
}

/// Update a rack role.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/rack_roles/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Rack role id"),
    ),
    request_body = RackRoleUpdatePayload,
    responses(
        (status = 200, description = "Rack role updated", body = RackRoleResponse),
        (status = 404, description = "Rack role not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Rack role update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Rack role update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_rack_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<RackRoleUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match update_role(&state, &request_context, id, payload).await {
        Ok(Some(record)) => match mask(&state, record).await {
            Ok(record) => (StatusCode::OK, Json(map_rack_role(record))).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Rack role not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a rack role.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/rack_roles/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Rack role id"),
    ),
    responses(
        (status = 204, description = "Rack role deleted"),
        (status = 404, description = "Rack role not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Rack role delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Rack role delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_rack_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        &state,
        &request_context,
    );
    match state.repositories.rack_roles.delete(id, &mut access).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}

/// Bulk-create rack roles.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/rack_roles/bulk",
    tag = "inventory",
    request_body = RackRoleBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk rack role create result", body = BulkRackRoleResponse),
        (status = "4XX", description = "Bulk rack role create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk rack role create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_rack_roles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<RackRoleBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    // The whole request is parsed and validated before the batch transaction
    // starts: a malformed item is a request error, not a partial result.
    let mut candidates = Vec::new();
    for (index, p) in payload.items.into_iter().enumerate() {
        let name = match parse_required_string(&p.name, "name") {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let outcome = match validate_subject_custom_fields(
            &state,
            RACK_ROLE_CONTENT_TYPE,
            p.custom_fields,
            piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
                require_complete: true,
                ..Default::default()
            },
        )
        .await
        {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let role = NewRackRole {
            id: Uuid::now_v7(),
            slug: resolve_slug(p.slug, &name),
            name,
            color: p.color,
            description: p.description,
            owner_id: None,
            custom_fields: Some(outcome.custom_field_data),
        };
        let secret_intents = match state
            .services
            .custom_field_values
            .prepare_secret_intents(role.id, outcome.secret_intents)
        {
            Ok(inputs) => inputs,
            Err(error) => return handle_app_error(error),
        };
        candidates.push(NewRackRoleCandidate {
            role,
            secret_intents,
        });
    }

    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        &state,
        &request_context,
    );
    let result = match state
        .repositories
        .rack_roles
        .bulk_create(&candidates, &mut access)
        .await
    {
        Ok(result) => result,
        Err(error) => return handle_app_error(error),
    };
    let BulkCreateResult {
        mut created,
        errors,
    } = result;
    if let Err(error) = mask_page(&state, &mut created).await {
        tracing::error!(%error, "Rack role bulk projection failed after writes");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": "Custom-field projection failed after bulk writes; created_ids are committed",
                "created_ids": created.iter().map(|role| role.id).collect::<Vec<_>>(),
                "errors": errors,
            })),
        )
            .into_response();
    }

    (
        StatusCode::OK,
        Json(BulkRackRoleResponse {
            created: created.into_iter().map(map_rack_role).collect(),
            errors,
        }),
    )
        .into_response()
}
