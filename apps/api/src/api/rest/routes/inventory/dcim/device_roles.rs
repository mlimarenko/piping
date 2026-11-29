use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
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
use piping_inventory_domain::inventory::domain::DeviceRole;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::device_role_repository::{
    DEVICE_ROLE_COLUMNS, DEVICE_ROLE_CONTENT_TYPE,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::repository::DeviceRoleChanges;
use piping_inventory_domain::shared::list_query::parse_csv_strings;
use piping_inventory_domain::shared::request_context::RequestContext;
use super::super::list_fields::prepare_inventory_ordering;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::observability::{EventFields, log_error_event};

use super::super::{
    BulkCreateRequest, BulkCreateResponse, DeviceRolePayload, InventoryListEnvelope,
    bump_host_config_cache_generation, masked_custom_fields, masked_custom_fields_page,
    parse_required_string, parse_uuid, push_bulk_error, require_bulk_items,
    validate_subject_custom_fields,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};

async fn mask(state: &AppState, mut role: DeviceRole) -> Result<DeviceRole, AppError> {
    let raw = role
        .custom_fields
        .take()
        .unwrap_or_else(|| serde_json::json!({}));
    role.custom_fields =
        Some(masked_custom_fields(state, DEVICE_ROLE_CONTENT_TYPE, role.id, &raw).await?);
    Ok(role)
}

/// The typed Inventory row scope of one device-role read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
async fn catalog_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    match resolve_typed_inventory_read_decision(state, context, DEVICE_ROLE_CONTENT_TYPE, &[])
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// The custom-field merge base of one device-role write. This is a deliberate
/// metadata read without a row policy: the write itself is decided inside its
/// transaction, and a required custom field the payload omits keeps its stored
/// value.
async fn stored_custom_fields(
    state: &AppState,
    role_id: Uuid,
) -> Result<serde_json::Value, AppError> {
    Ok(state
        .services
        .inventory_admin
        .get_device_role(role_id, None)
        .await?
        .and_then(|role| role.custom_fields)
        .unwrap_or_else(|| serde_json::json!({})))
}

async fn create_role(
    state: &AppState,
    request_context: &RequestContext,
    payload: DeviceRolePayload,
) -> Result<DeviceRole, AppError> {
    let name = parse_required_string(&payload.name, "name")?;
    let outcome = validate_subject_custom_fields(
        state,
        DEVICE_ROLE_CONTENT_TYPE,
        payload.custom_fields,
        piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
            require_complete: true,
            ..Default::default()
        },
    )
    .await?;
    let role = DeviceRole {
        id: Uuid::now_v7(),
        name,
        slug: payload.slug,
        color: payload.color,
        vm_role: payload.vm_role,
        description: payload.description,
        custom_fields: Some(outcome.custom_field_data),
        ..Default::default()
    };
    let inputs = state
        .services
        .custom_field_values
        .prepare_secret_intents(role.id, outcome.secret_intents)?;
    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        state,
        request_context,
    );
    state
        .repositories
        .device_roles
        .create_with_secret_intents(&role, inputs, &mut access)
        .await
}

async fn update_role(
    state: &AppState,
    request_context: &RequestContext,
    role_id: Uuid,
    payload: DeviceRolePayload,
) -> Result<DeviceRole, AppError> {
    let name = parse_required_string(&payload.name, "name")?;
    // The payload's custom fields are merged into the stored map before the
    // write, so the merge base is captured here and re-checked under the row
    // lock: a concurrent custom-field or secret-reference write must not be
    // overwritten by this snapshot.
    let custom_fields_base = stored_custom_fields(state, role_id).await?;
    let writes_custom_fields = payload.custom_fields.is_some();
    let outcome = validate_subject_custom_fields(
        state,
        DEVICE_ROLE_CONTENT_TYPE,
        payload.custom_fields,
        piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
            existing_values: custom_fields_base.clone(),
            entity_id: Some(role_id),
            require_complete: true,
            ..Default::default()
        },
    )
    .await?;
    let changes = DeviceRoleChanges {
        name: Some(name),
        slug: payload.slug,
        color: payload.color,
        vm_role: payload.vm_role,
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
        .device_roles
        .update_with_secret_intents(role_id, &changes, inputs, &mut access)
        .await
}

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct DeviceRoleListQuery {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub search: Option<String>,
    pub vm_role: Option<String>,
    pub ordering: Option<String>,
}

/// List device roles.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/device_roles",
    tag = "inventory",
    params(DeviceRoleListQuery),
    responses(
        (status = 200, description = "Device roles", body = InventoryListEnvelope<DeviceRole>),
        (status = "4XX", description = "Device role list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Device role list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_device_roles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<DeviceRoleListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match catalog_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let search = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("%{s}%"));
    let ordering = match prepare_inventory_ordering(
        &state,
        &request_context,
        DEVICE_ROLE_CONTENT_TYPE,
        query.ordering.as_deref(),
        DEVICE_ROLE_COLUMNS,
    )
    .await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let service = state.services.inventory_admin.clone();
    match service
        .list_device_roles(
            piping_inventory_domain::inventory::application::InventoryListQuery::new(
                query.limit,
                query.offset,
                search,
            )
            .with_vm_role(parse_csv_strings(query.vm_role.as_deref()))
            .with_ordering(ordering),
            visibility.as_ref(),
        )
        .await
    {
        Ok((mut items, total)) => {
            let values = items
                .iter()
                .map(|item| {
                    (
                        item.id,
                        item.custom_fields
                            .clone()
                            .unwrap_or_else(|| serde_json::json!({})),
                    )
                })
                .collect();
            let masked =
                match masked_custom_fields_page(&state, DEVICE_ROLE_CONTENT_TYPE, values).await {
                    Ok(values) => values,
                    Err(error) => return handle_app_error(error),
                };
            for (item, value) in items.iter_mut().zip(masked) {
                item.custom_fields = Some(value);
            }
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

/// Get a device role.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/device_roles/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Device role id"),
    ),
    responses(
        (status = 200, description = "Device role", body = DeviceRole),
        (status = 404, description = "Device role not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Device role get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Device role get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_device_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match catalog_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let role_id = match parse_uuid(&id, "device_role_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let service = state.services.inventory_admin.clone();
    match service.get_device_role(role_id, visibility.as_ref()).await {
        Ok(Some(role)) => match mask(&state, role).await {
            Ok(role) => (StatusCode::OK, Json(role)).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Device role not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a device role.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/device_roles",
    tag = "inventory",
    request_body = DeviceRolePayload,
    responses(
        (status = 201, description = "Device role created", body = DeviceRole),
        (status = "4XX", description = "Device role create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Device role create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_device_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<DeviceRolePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    match create_role(&state, &request_context, payload).await {
        Ok(role) => {
            bump_host_config_cache_generation(&state).await;
            match mask(&state, role).await {
                Ok(role) => (StatusCode::CREATED, Json(role)).into_response(),
                Err(error) => handle_app_error(error),
            }
        }
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create device roles.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/device_roles/bulk",
    tag = "inventory",
    request_body = BulkCreateRequest<DeviceRolePayload>,
    responses(
        (status = 200, description = "Bulk device role create result", body = BulkCreateResponse<DeviceRole>),
        (status = "4XX", description = "Bulk device role create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk device role create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_device_roles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<DeviceRolePayload>>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };

    let mut created = Vec::new();
    let mut errors = Vec::new();
    for (index, payload) in items.into_iter().enumerate() {
        // Every item goes through the same canonical writer and its own
        // transaction, so a refused candidate reports its own outcome and leaves
        // no row behind.
        match create_role(&state, &request_context, payload).await {
            Ok(role) => created.push(role),
            Err(error) => push_bulk_error(&mut errors, index, error),
        }
    }
    if !created.is_empty() {
        bump_host_config_cache_generation(&state).await;
    }
    let values = created
        .iter()
        .map(|item| {
            (
                item.id,
                item.custom_fields
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({})),
            )
        })
        .collect();
    let masked = match masked_custom_fields_page(&state, DEVICE_ROLE_CONTENT_TYPE, values).await {
        Ok(values) => values,
        Err(error) => {
            tracing::error!(%error, "Device role bulk projection failed after writes");
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({
            "error": "Custom-field projection failed after bulk writes; created_ids are committed",
            "created_ids": created.iter().map(|item| item.id).collect::<Vec<_>>(),
            "errors": errors,
        }))).into_response();
        }
    };
    for (item, value) in created.iter_mut().zip(masked) {
        item.custom_fields = Some(value);
    }

    (StatusCode::OK, Json(BulkCreateResponse { created, errors })).into_response()
}

/// Update a device role.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/device_roles/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Device role id"),
    ),
    request_body = DeviceRolePayload,
    responses(
        (status = 200, description = "Device role updated", body = DeviceRole),
        (status = 404, description = "Device role not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Device role update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Device role update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_device_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<DeviceRolePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let role_id = match parse_uuid(&id, "device_role_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match update_role(&state, &request_context, role_id, payload).await {
        Ok(role) => {
            bump_host_config_cache_generation(&state).await;
            match mask(&state, role).await {
                Ok(role) => (StatusCode::OK, Json(role)).into_response(),
                Err(error) => handle_app_error(error),
            }
        }
        Err(error) => handle_app_error(error),
    }
}

/// Delete a device role.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/device_roles/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Device role id"),
    ),
    responses(
        (status = 204, description = "Device role deleted"),
        (status = 404, description = "Device role not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Device role delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Device role delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_device_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let role_id = match parse_uuid(&id, "device_role_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let service = state.services.inventory_admin.clone();
    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        &state,
        &request_context,
    );
    match service.delete_device_role(role_id, &mut access).await {
        Ok(role) => {
            if let Err(error) = state
                .services
                .playbooks
                .prune_deleted_role_from_target_sets(role_id, &role.name)
                .await
            {
                log_error_event(
                    "playbooks.target_set.role_selector_prune_failed",
                    "target_set_role_selector_prune_failed",
                    error.to_string(),
                    EventFields::default()
                        .with_request_id(request_id.0.clone())
                        .with_operation("delete_device_role")
                        .with_resource("device_role", role_id.to_string()),
                );
            }
            bump_host_config_cache_generation(&state).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}
