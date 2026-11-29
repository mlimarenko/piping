//! Modules REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `ModuleRepository` on `AppState`. Reads resolve the caller's typed Inventory
//! row predicate once per request; writes pass the transaction-bound
//! `MutationAccess` decision port.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    InventoryReadPolicyContext, InventoryReadVisibility, resolve_inventory_read_context,
};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::{build_request_context, project_inventory_delete_error};
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::module_repository::{
    MODULE_CONTENT_TYPE, ModuleFilter,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    BulkModuleResult, MODULE_COLUMNS, ModuleRecord, ModuleRepository, NewModule, UpdateModule,
    parse_csv_strings, parse_csv_uuids,
};
use piping_inventory_domain::shared::list_query::SortSpec;
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::errors::AppError;

use super::super::{InventoryListEnvelope, parse_uuid};

/// Query parameters for module listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ModuleListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    /// Comma-separated device ids; matches any (`IN`).
    pub device_id: Option<String>,
    /// Comma-separated module bay ids; matches any (`IN`).
    pub module_bay_id: Option<String>,
    /// Comma-separated module type ids; matches any (`IN`).
    pub module_type_id: Option<String>,
    /// Comma-separated module statuses; matches any (`IN`).
    pub status: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModuleCreatePayload {
    pub device_id: String,
    pub module_bay_id: String,
    pub module_type_id: String,
    pub status: Option<String>,
    pub serial: Option<String>,
    pub asset_tag: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModuleUpdatePayload {
    pub status: Option<String>,
    pub serial: Option<String>,
    /// Pass `null` explicitly to clear the asset tag; omit to leave unchanged.
    pub asset_tag: Option<Option<String>>,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ModuleBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<ModuleCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ModuleResponse {
    pub id: Uuid,
    pub device_id: Uuid,
    pub module_bay_id: Uuid,
    pub module_bay_name: Option<String>,
    pub module_type_id: Uuid,
    pub module_type_name: Option<String>,
    pub status: String,
    pub serial: String,
    pub asset_tag: Option<String>,
    pub description: String,
    pub is_bay_compatible: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkModuleResponse {
    pub created: Vec<ModuleResponse>,
    pub errors: Vec<String>,
}

fn map_module(record: ModuleRecord) -> ModuleResponse {
    ModuleResponse {
        id: record.id,
        device_id: record.device_id,
        module_bay_id: record.module_bay_id,
        module_bay_name: record.module_bay_name,
        module_type_id: record.module_type_id,
        module_type_name: record.module_type_name,
        status: record.status,
        serial: record.serial,
        asset_tag: record.asset_tag,
        description: record.description,
        is_bay_compatible: record.is_bay_compatible,
    }
}

fn map_bulk_module_result(result: BulkModuleResult) -> BulkModuleResponse {
    BulkModuleResponse {
        created: result.created.into_iter().map(map_module).collect(),
        errors: result.errors,
    }
}

fn read_predicate(decision: InventoryReadVisibility) -> Result<VisibilityPredicate, AppError> {
    match decision {
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
    }
}

/// The typed Inventory row scope of one module read. The class is coarse, so only
/// the identity and the `dcim.module` discriminator are representable.
fn module_read_predicate(
    policy_context: &InventoryReadPolicyContext,
) -> Result<VisibilityPredicate, AppError> {
    read_predicate(policy_context.compile(MODULE_CONTENT_TYPE, &[])?)
}

/// List modules.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/modules",
    tag = "inventory",
    params(ModuleListQuery),
    responses(
        (status = 200, description = "Modules", body = InventoryListEnvelope<ModuleResponse>),
        (status = "4XX", description = "Module list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Module list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_modules(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ModuleListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let read_context = match resolve_inventory_read_context(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match module_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let device_id = match parse_csv_uuids(query.device_id.as_deref(), "device_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let module_bay_id = match parse_csv_uuids(query.module_bay_id.as_deref(), "module_bay_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let module_type_id = match parse_csv_uuids(query.module_type_id.as_deref(), "module_type_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let status = parse_csv_strings(query.status.as_deref());

    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        MODULE_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let filter = ModuleFilter {
        search: piping_inventory_domain::shared::list_query::search_pattern(
            query.search.as_deref(),
        ),
        device_id,
        module_bay_id,
        module_type_id,
        status,
        sort,
        visibility: (!visibility.is_always()).then_some(visibility),
    };
    match state
        .repositories
        .modules
        .list(filter, query.limit, query.offset)
        .await
    {
        Ok((records, total)) => {
            let items: Vec<ModuleResponse> = records.into_iter().map(map_module).collect();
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

/// Get a module.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/modules/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Module id"),
    ),
    responses(
        (status = 200, description = "Module", body = ModuleResponse),
        (status = 404, description = "Module not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Module get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Module get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_module(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let read_context = match resolve_inventory_read_context(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match module_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .modules
        .get_visible_by_id(id, &visibility)
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_module(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Module not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a module.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/modules",
    tag = "inventory",
    request_body = ModuleCreatePayload,
    responses(
        (status = 201, description = "Module created", body = ModuleResponse),
        (status = "4XX", description = "Module create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Module create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_module(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ModuleCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let device_id = match parse_uuid(&payload.device_id, "device_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let module_bay_id = match parse_uuid(&payload.module_bay_id, "module_bay_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let module_type_id = match parse_uuid(&payload.module_type_id, "module_type_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let new_module = NewModule {
        id: Uuid::now_v7(),
        device_id,
        module_bay_id,
        module_type_id,
        status: payload.status,
        serial: payload.serial,
        asset_tag: payload.asset_tag,
        description: payload.description,
    };

    match state
        .repositories
        .modules
        .create(
            &new_module,
            &mut MutationAccess::new(&state, &request_context),
        )
        .await
    {
        Ok(record) => (StatusCode::CREATED, Json(map_module(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a module.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/modules/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Module id"),
    ),
    request_body = ModuleUpdatePayload,
    responses(
        (status = 200, description = "Module updated", body = ModuleResponse),
        (status = 404, description = "Module not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Module update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Module update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_module(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<ModuleUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let changes = UpdateModule {
        status: payload.status,
        serial: payload.serial,
        asset_tag: payload.asset_tag,
        description: payload.description,
    };

    match state
        .repositories
        .modules
        .update(
            id,
            &changes,
            &mut MutationAccess::new(&state, &request_context),
        )
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_module(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Module not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a module.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/modules/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Module id"),
    ),
    responses(
        (status = 204, description = "Module deleted"),
        (status = "4XX", description = "Module delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Module delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_module(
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
    match state
        .repositories
        .modules
        .delete(id, &mut MutationAccess::new(&state, &request_context))
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}

/// Bulk-create modules.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/modules/bulk",
    tag = "inventory",
    request_body = ModuleBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk module create result", body = BulkModuleResponse),
        (status = "4XX", description = "Bulk module create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk module create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_modules(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ModuleBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let mut items = Vec::new();
    for (index, p) in payload.items.into_iter().enumerate() {
        let device_id = match parse_uuid(&p.device_id, "device_id") {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let module_bay_id = match parse_uuid(&p.module_bay_id, "module_bay_id") {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let module_type_id = match parse_uuid(&p.module_type_id, "module_type_id") {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        items.push(NewModule {
            id: Uuid::now_v7(),
            device_id,
            module_bay_id,
            module_type_id,
            status: p.status,
            serial: p.serial,
            asset_tag: p.asset_tag,
            description: p.description,
        });
    }

    match state
        .repositories
        .modules
        .bulk_create(&items, &mut MutationAccess::new(&state, &request_context))
        .await
    {
        Ok(result) => (StatusCode::OK, Json(map_bulk_module_result(result))).into_response(),
        Err(error) => handle_app_error(error),
    }
}
