use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::Deserialize;
use uuid::Uuid;

use super::super::list_fields::prepare_inventory_ordering;
use crate::api::connection_target_visibility::{
    InventoryReadVisibility, resolve_inventory_read_context,
    resolve_typed_inventory_read_decision,
};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::{build_request_context, project_inventory_delete_error};
use crate::api::rest::routes::inventory::association_access::{
    HostVisibility, resolve_inventory_type_read_predicate,
};
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::inventory::domain::DeviceType;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    parse_csv_uuids, DEVICE_TYPE_COLUMNS,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::device_type_repository::{
    COOLING_INTAKE_TEMPLATE_CONTENT_TYPE, COOLING_OUTFLOW_TEMPLATE_CONTENT_TYPE,
    DEVICE_TYPE_CONTENT_TYPE,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::manufacturer_repository::MANUFACTURER_CONTENT_TYPE;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::repository::{
    DeviceTypeChanges, DeviceTypeReadScope,
};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{
    BulkCreateRequest, BulkCreateResponse, DeviceTypeListRowResponse, DeviceTypePayload,
    InventoryListEnvelope, bump_host_config_cache_generation, masked_custom_fields,
    masked_custom_fields_page, parse_required_string, parse_uuid, push_bulk_error,
    require_bulk_items, validate_subject_custom_fields,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};

async fn mask(state: &AppState, mut item: DeviceType) -> Result<DeviceType, AppError> {
    let raw = item
        .custom_fields
        .take()
        .unwrap_or_else(|| serde_json::json!({}));
    item.custom_fields =
        Some(masked_custom_fields(state, DEVICE_TYPE_CONTENT_TYPE, item.id, &raw).await?);
    Ok(item)
}

/// The typed Inventory row scope of one device-type read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
async fn row_scope(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    match resolve_typed_inventory_read_decision(state, context, DEVICE_TYPE_CONTENT_TYPE, &[])
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// Scope of one class this read renders beside the device-type row: the joined
/// manufacturer label or one attached cooling-template count. A class the
/// caller may not read is the constant `Never` — no label and zero children —
/// never a widened projection and never a refused device-type read.
async fn attached_class_scope(
    state: &AppState,
    context: &RequestContext,
    policy_context: &crate::api::connection_target_visibility::InventoryReadPolicyContext,
    host_visibility: &mut HostVisibility,
    token: &str,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let predicate = resolve_inventory_type_read_predicate(
        state,
        context,
        policy_context,
        host_visibility,
        token,
    )
    .await?;
    Ok((!predicate.is_always()).then_some(predicate))
}

/// The complete read scope of a device-type list or detail response.
async fn read_scope(
    state: &AppState,
    context: &RequestContext,
) -> Result<DeviceTypeReadScope, AppError> {
    let rows = row_scope(state, context).await?;
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let mut host_visibility = HostVisibility::default();
    let manufacturer_label = attached_class_scope(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        MANUFACTURER_CONTENT_TYPE,
    )
    .await?;
    let intake_templates = attached_class_scope(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        COOLING_INTAKE_TEMPLATE_CONTENT_TYPE,
    )
    .await?;
    let outflow_templates = attached_class_scope(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        COOLING_OUTFLOW_TEMPLATE_CONTENT_TYPE,
    )
    .await?;
    Ok(DeviceTypeReadScope {
        rows,
        manufacturer_label,
        intake_templates,
        outflow_templates,
    })
}

/// The merge base of one device-type custom-field write: the stored map the
/// canonical service validates and merges into. This is a deliberate metadata
/// read without a row policy — the write itself is decided inside its
/// transaction on the locked row.
async fn stored_custom_fields(state: &AppState, id: Uuid) -> Result<serde_json::Value, AppError> {
    Ok(state
        .services
        .inventory_admin
        .get_device_type(id, &DeviceTypeReadScope::default())
        .await?
        .and_then(|device_type| device_type.custom_fields)
        .unwrap_or_else(|| serde_json::json!({})))
}

/// The count scopes of a mutation response. The row scope is deliberately absent:
/// authority over the stored row was decided inside the writer's transaction, so
/// the response needs no second row predicate. The two child classes keep the
/// caller's actual visibility — no child read renders zero, not every child.
async fn mutation_count_scope(
    state: &AppState,
    context: &RequestContext,
) -> Result<DeviceTypeReadScope, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let mut host_visibility = HostVisibility::default();
    let intake_templates = attached_class_scope(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        COOLING_INTAKE_TEMPLATE_CONTENT_TYPE,
    )
    .await?;
    let outflow_templates = attached_class_scope(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        COOLING_OUTFLOW_TEMPLATE_CONTENT_TYPE,
    )
    .await?;
    Ok(DeviceTypeReadScope {
        rows: None,
        manufacturer_label: None,
        intake_templates,
        outflow_templates,
    })
}

async fn create_type(
    state: &AppState,
    request_context: &RequestContext,
    payload: DeviceTypePayload,
) -> Result<DeviceType, AppError> {
    let manufacturer_id = parse_uuid(
        &parse_required_string(&payload.manufacturer_id, "manufacturer_id")?,
        "manufacturer_id",
    )?;
    let model = parse_required_string(&payload.model, "model")?;
    let slug = parse_required_string(&payload.slug, "slug")?;
    let outcome = validate_subject_custom_fields(
        state,
        DEVICE_TYPE_CONTENT_TYPE,
        payload.custom_fields,
        piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
            require_complete: true,
            ..Default::default()
        },
    )
    .await?;
    let device_type = DeviceType {
        id: Uuid::now_v7(),
        manufacturer_id,
        model,
        slug,
        // Create has no stored value to keep: an omitted or explicitly null
        // nested value is simply unset on the new row.
        cooling_method: payload.cooling_method.flatten(),
        end_of_life: payload.end_of_life.flatten(),
        description: payload.description,
        comments: payload.comments,
        custom_fields: Some(outcome.custom_field_data),
        ..DeviceType::default()
    };
    let inputs = state
        .services
        .custom_field_values
        .prepare_secret_intents(device_type.id, outcome.secret_intents)?;
    let scope = mutation_count_scope(state, request_context).await?;
    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        state,
        request_context,
    );
    state
        .services
        .inventory_admin
        .create_device_type(device_type, inputs, &scope, &mut access)
        .await
}

async fn update_type(
    state: &AppState,
    request_context: &RequestContext,
    device_type_id: Uuid,
    payload: DeviceTypePayload,
) -> Result<DeviceType, AppError> {
    let manufacturer_id = parse_uuid(
        &parse_required_string(&payload.manufacturer_id, "manufacturer_id")?,
        "manufacturer_id",
    )?;
    let model = parse_required_string(&payload.model, "model")?;
    let slug = parse_required_string(&payload.slug, "slug")?;
    // The payload's custom fields are merged into the stored map before the
    // write, so the merge base is captured here and re-checked under the row
    // lock: a concurrent custom-field or secret-reference write must not be
    // overwritten by this snapshot.
    let custom_fields_base = stored_custom_fields(state, device_type_id).await?;
    let writes_custom_fields = payload.custom_fields.is_some();
    let outcome = validate_subject_custom_fields(
        state,
        DEVICE_TYPE_CONTENT_TYPE,
        payload.custom_fields,
        piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
            existing_values: custom_fields_base.clone(),
            entity_id: Some(device_type_id),
            require_complete: true,
            ..Default::default()
        },
    )
    .await?;
    let changes = DeviceTypeChanges {
        manufacturer_id,
        model,
        slug,
        cooling_method: payload.cooling_method,
        end_of_life: payload.end_of_life,
        description: payload.description,
        comments: payload.comments,
        // A payload that carries no custom fields leaves the stored column
        // untouched; only an explicit payload merges and writes it back.
        custom_fields: writes_custom_fields.then_some(outcome.custom_field_data),
        custom_fields_base: writes_custom_fields.then_some(custom_fields_base),
    };
    let inputs = state
        .services
        .custom_field_values
        .prepare_secret_intents(device_type_id, outcome.secret_intents)?;
    let scope = mutation_count_scope(state, request_context).await?;
    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        state,
        request_context,
    );
    state
        .services
        .inventory_admin
        .update_device_type(device_type_id, &changes, inputs, &scope, &mut access)
        .await
}

/// Query parameters for device-type listing — pagination, free-text search, and
/// allowlisted sorting.
///
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct DeviceTypeListQuery {
    /// Comma-separated manufacturer ids; matches any (`IN`).
    pub manufacturer_id: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    /// Case-insensitive substring search on device-type model.
    pub search: Option<String>,
    pub ordering: Option<String>,
}

/// List device types.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/device_types",
    tag = "inventory",
    params(DeviceTypeListQuery),
    responses(
        (status = 200, description = "Device types", body = InventoryListEnvelope<DeviceTypeListRowResponse>),
        (status = "4XX", description = "Device type list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Device type list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_device_types(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<DeviceTypeListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let scope = match read_scope(&state, &request_context).await {
        Ok(scope) => scope,
        Err(error) => return handle_app_error(error),
    };
    let ordering = match prepare_inventory_ordering(
        &state,
        &request_context,
        DEVICE_TYPE_CONTENT_TYPE,
        query.ordering.as_deref(),
        DEVICE_TYPE_COLUMNS,
    )
    .await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let manufacturer_id = match parse_csv_uuids(query.manufacturer_id.as_deref(), "manufacturer_id")
    {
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
        .map(|s| format!("%{}%", s));
    let service = state.services.inventory_admin.clone();
    match service
        .list_device_types_hydrated(
            piping_inventory_domain::inventory::application::InventoryListQuery::new(
                query.limit,
                query.offset,
                search,
            )
            .with_manufacturer_id(manufacturer_id)
            .with_ordering(ordering),
            &scope,
        )
        .await
    {
        Ok((rows, total)) => {
            let values = rows
                .iter()
                .map(|row| {
                    (
                        row.record.id,
                        row.record
                            .custom_fields
                            .clone()
                            .unwrap_or_else(|| serde_json::json!({})),
                    )
                })
                .collect();
            let masked =
                match masked_custom_fields_page(&state, DEVICE_TYPE_CONTENT_TYPE, values).await {
                    Ok(values) => values,
                    Err(error) => return handle_app_error(error),
                };
            let items: Vec<DeviceTypeListRowResponse> = rows
                .into_iter()
                .zip(masked)
                .map(|(row, custom_fields)| DeviceTypeListRowResponse {
                    custom_fields: Some(custom_fields),
                    cooling_method: row.record.cooling_method,
                    end_of_life: row.record.end_of_life,
                    cooling_intake_template_count: row.record.cooling_intake_template_count,
                    cooling_outflow_template_count: row.record.cooling_outflow_template_count,
                    id: row.record.id,
                    external_id: row.record.external_id,
                    manufacturer_id: row.record.manufacturer_id,
                    manufacturer_name: row.manufacturer_name,
                    model: row.record.model,
                    slug: row.record.slug,
                    default_platform_id: row.record.default_platform_id,
                    part_number: row.record.part_number,
                    u_height: row.record.u_height,
                    is_full_depth: row.record.is_full_depth,
                    subdevice_role: row.record.subdevice_role,
                    airflow: row.record.airflow,
                    weight: row.record.weight,
                    weight_unit: row.record.weight_unit,
                    front_image: row.record.front_image,
                    rear_image: row.record.rear_image,
                    description: row.record.description,
                    comments: row.record.comments,
                })
                .collect();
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

/// Get a device type.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/device_types/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Device type id"),
    ),
    responses(
        (status = 200, description = "Device type", body = DeviceType),
        (status = 404, description = "Device type not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Device type get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Device type get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_device_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let scope = match read_scope(&state, &request_context).await {
        Ok(scope) => scope,
        Err(error) => return handle_app_error(error),
    };
    let device_type_id = match parse_uuid(&id, "device_type_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let service = state.services.inventory_admin.clone();
    match service.get_device_type(device_type_id, &scope).await {
        Ok(Some(item)) => match mask(&state, item).await {
            Ok(item) => (StatusCode::OK, Json(item)).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Device type not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a device type.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/device_types",
    tag = "inventory",
    request_body = DeviceTypePayload,
    responses(
        (status = 201, description = "Device type created", body = DeviceType),
        (status = "4XX", description = "Device type create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Device type create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_device_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<DeviceTypePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    match create_type(&state, &request_context, payload).await {
        Ok(item) => {
            bump_host_config_cache_generation(&state).await;
            match mask(&state, item).await {
                Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
                Err(error) => handle_app_error(error),
            }
        }
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create device types.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/device_types/bulk",
    tag = "inventory",
    request_body = BulkCreateRequest<DeviceTypePayload>,
    responses(
        (status = 200, description = "Bulk device type create result", body = BulkCreateResponse<DeviceType>),
        (status = "4XX", description = "Bulk device type create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk device type create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_device_types(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<DeviceTypePayload>>,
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
        match create_type(&state, &request_context, payload).await {
            Ok(item) => created.push(item),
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
    let masked = match masked_custom_fields_page(&state, DEVICE_TYPE_CONTENT_TYPE, values).await {
        Ok(values) => values,
        Err(error) => {
            tracing::error!(%error, "Device type bulk projection failed after writes");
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

/// Update a device type.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/device_types/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Device type id"),
    ),
    request_body = DeviceTypePayload,
    responses(
        (status = 200, description = "Device type updated", body = DeviceType),
        (status = 404, description = "Device type not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Device type update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Device type update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_device_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<DeviceTypePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let device_type_id = match parse_uuid(&id, "device_type_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match update_type(&state, &request_context, device_type_id, payload).await {
        Ok(item) => {
            bump_host_config_cache_generation(&state).await;
            match mask(&state, item).await {
                Ok(item) => (StatusCode::OK, Json(item)).into_response(),
                Err(error) => handle_app_error(error),
            }
        }
        Err(error) => handle_app_error(error),
    }
}

/// Delete a device type.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/device_types/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Device type id"),
    ),
    responses(
        (status = 204, description = "Device type deleted"),
        (status = 404, description = "Device type not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Device type delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Device type delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_device_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let device_type_id = match parse_uuid(&id, "device_type_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let service = state.services.inventory_admin.clone();
    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        &state,
        &request_context,
    );
    match service
        .delete_device_type(device_type_id, &mut access)
        .await
    {
        Ok(()) => {
            bump_host_config_cache_generation(&state).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}
