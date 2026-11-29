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
use piping_inventory_domain::inventory::domain::Manufacturer;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::manufacturer_repository::{
    MANUFACTURER_COLUMNS, MANUFACTURER_CONTENT_TYPE,
};
use piping_inventory_domain::shared::list_query::SortSpec;
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{
    BulkCreateRequest, BulkCreateResponse, InventoryListEnvelope, ManufacturerPayload,
    bump_host_config_cache_generation, masked_custom_fields, masked_custom_fields_page,
    parse_required_string, parse_uuid, push_bulk_error, require_bulk_items,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ManufacturerListQuery {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub search: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

/// The typed Inventory row scope of one manufacturer read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
async fn manufacturer_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    match resolve_typed_inventory_read_decision(state, context, MANUFACTURER_CONTENT_TYPE, &[])
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// List manufacturers.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/manufacturers",
    tag = "inventory",
    params(ManufacturerListQuery),
    responses(
        (status = 200, description = "Manufacturers", body = InventoryListEnvelope<Manufacturer>),
        (status = "4XX", description = "Manufacturer list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Manufacturer list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_manufacturers(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ManufacturerListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match manufacturer_read_visibility(&state, &request_context).await {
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
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        MANUFACTURER_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let service = state.services.inventory_admin.clone();
    match service
        .list_manufacturers(
            piping_inventory_domain::inventory::application::InventoryListQuery::new(
                query.limit,
                query.offset,
                search,
            )
            .with_sort(sort),
            visibility.as_ref(),
        )
        .await
    {
        Ok((mut items, total)) => {
            // One batched canonical masking pass for the whole page: secret
            // values are never returned raw, and the stored column is untouched.
            let cf_entities: Vec<(Uuid, serde_json::Value)> = items
                .iter()
                .map(|item| {
                    (
                        item.id,
                        item.custom_fields
                            .clone()
                            .unwrap_or(serde_json::Value::Null),
                    )
                })
                .collect();
            match masked_custom_fields_page(&state, MANUFACTURER_CONTENT_TYPE, cf_entities).await {
                Ok(masked) => {
                    for (item, view) in items.iter_mut().zip(masked) {
                        item.custom_fields = Some(view);
                    }
                }
                Err(error) => return handle_app_error(error),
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

/// Get a manufacturer.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/manufacturers/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Manufacturer ID"),
    ),
    responses(
        (status = 200, description = "Manufacturer", body = Manufacturer),
        (status = 404, description = "Manufacturer not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Manufacturer get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Manufacturer get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_manufacturer(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match manufacturer_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let manufacturer_id = match parse_uuid(&id, "manufacturer_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let service = state.services.inventory_admin.clone();
    match service
        .get_manufacturer(manufacturer_id, visibility.as_ref())
        .await
    {
        Ok(Some(mut manufacturer)) => {
            let raw = manufacturer
                .custom_fields
                .clone()
                .unwrap_or(serde_json::Value::Null);
            match masked_custom_fields(&state, MANUFACTURER_CONTENT_TYPE, manufacturer.id, &raw)
                .await
            {
                Ok(view) => manufacturer.custom_fields = Some(view),
                Err(error) => return handle_app_error(error),
            }
            (StatusCode::OK, Json(manufacturer)).into_response()
        }
        Ok(None) => handle_app_error(AppError::NotFound("Manufacturer not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a manufacturer.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/manufacturers",
    tag = "inventory",
    request_body = ManufacturerPayload,
    responses(
        (status = 201, description = "Manufacturer created", body = Manufacturer),
        (status = "4XX", description = "Manufacturer create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Manufacturer create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_manufacturer(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ManufacturerPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let name = match parse_required_string(&payload.name, "name") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let slug = match parse_required_string(&payload.slug, "slug") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let manufacturer = Manufacturer {
        id: Uuid::now_v7(),
        external_id: None,
        name,
        slug,
        description: payload.description,
        piping_synced_at: None,
        ..Default::default()
    };
    let service = state.services.inventory_admin.clone();
    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        &state,
        &request_context,
    );
    match service
        .create_manufacturer(manufacturer, Vec::new(), &mut access)
        .await
    {
        Ok(mut stored) => {
            let raw = stored
                .custom_fields
                .clone()
                .unwrap_or(serde_json::Value::Null);
            match masked_custom_fields(&state, MANUFACTURER_CONTENT_TYPE, stored.id, &raw).await {
                Ok(view) => stored.custom_fields = Some(view),
                Err(error) => return handle_app_error(error),
            }
            bump_host_config_cache_generation(&state).await;
            (StatusCode::CREATED, Json(stored)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create manufacturers.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/manufacturers/bulk",
    tag = "inventory",
    request_body = BulkCreateRequest<ManufacturerPayload>,
    responses(
        (status = 200, description = "Bulk manufacturer create result", body = BulkCreateResponse<Manufacturer>),
        (status = "4XX", description = "Bulk manufacturer create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk manufacturer create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_manufacturers(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<ManufacturerPayload>>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };

    let service = state.services.inventory_admin.clone();
    let mut created = Vec::new();
    let mut errors = Vec::new();

    for (index, payload) in items.into_iter().enumerate() {
        let name = match parse_required_string(&payload.name, "name") {
            Ok(value) => value,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        let slug = match parse_required_string(&payload.slug, "slug") {
            Ok(value) => value,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        let manufacturer = Manufacturer {
            id: Uuid::now_v7(),
            external_id: None,
            name,
            slug,
            description: payload.description,
            piping_synced_at: None,
            ..Default::default()
        };

        let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
            &state,
            &request_context,
        );
        match service
            .create_manufacturer(manufacturer, Vec::new(), &mut access)
            .await
        {
            Ok(stored) => created.push(stored),
            Err(error) => push_bulk_error(&mut errors, index, error),
        }
    }

    if !created.is_empty() {
        bump_host_config_cache_generation(&state).await;
        // The same batched canonical mask as the list: one pass, no per-item
        // masking and no raw persisted value in the response.
        let cf_entities: Vec<(Uuid, serde_json::Value)> = created
            .iter()
            .map(|item| {
                (
                    item.id,
                    item.custom_fields
                        .clone()
                        .unwrap_or(serde_json::Value::Null),
                )
            })
            .collect();
        match masked_custom_fields_page(&state, MANUFACTURER_CONTENT_TYPE, cf_entities).await {
            Ok(masked) => {
                for (item, view) in created.iter_mut().zip(masked) {
                    item.custom_fields = Some(view);
                }
            }
            Err(error) => return handle_app_error(error),
        }
    }

    (StatusCode::OK, Json(BulkCreateResponse { created, errors })).into_response()
}

/// Update a manufacturer.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/manufacturers/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Manufacturer ID"),
    ),
    request_body = ManufacturerPayload,
    responses(
        (status = 200, description = "Manufacturer updated", body = Manufacturer),
        (status = 404, description = "Manufacturer not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Manufacturer update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Manufacturer update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_manufacturer(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<ManufacturerPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let manufacturer_id = match parse_uuid(&id, "manufacturer_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let name = match parse_required_string(&payload.name, "name") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let slug = match parse_required_string(&payload.slug, "slug") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let service = state.services.inventory_admin.clone();

    let manufacturer = Manufacturer {
        id: manufacturer_id,
        external_id: None,
        name,
        slug,
        description: payload.description,
        piping_synced_at: None,
        ..Default::default()
    };

    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        &state,
        &request_context,
    );
    match service
        .update_manufacturer(manufacturer, Vec::new(), &mut access)
        .await
    {
        Ok(mut stored) => {
            let raw = stored
                .custom_fields
                .clone()
                .unwrap_or(serde_json::Value::Null);
            match masked_custom_fields(&state, MANUFACTURER_CONTENT_TYPE, stored.id, &raw).await {
                Ok(view) => stored.custom_fields = Some(view),
                Err(error) => return handle_app_error(error),
            }
            bump_host_config_cache_generation(&state).await;
            (StatusCode::OK, Json(stored)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Delete a manufacturer.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/manufacturers/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Manufacturer ID"),
    ),
    responses(
        (status = 204, description = "Manufacturer deleted"),
        (status = 404, description = "Manufacturer not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Manufacturer delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Manufacturer delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_manufacturer(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let manufacturer_id = match parse_uuid(&id, "manufacturer_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let service = state.services.inventory_admin.clone();
    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        &state,
        &request_context,
    );
    match service
        .delete_manufacturer(manufacturer_id, &mut access)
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
