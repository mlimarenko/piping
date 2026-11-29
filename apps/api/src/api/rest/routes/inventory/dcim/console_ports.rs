//! Console ports REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `ConsolePortRepository` on `AppState`.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    InventoryReadVisibility, InventoryReadPolicyContext, resolve_inventory_read_context,
};
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::console_port_repository::{
    CONSOLE_PORT_COLUMNS, CONSOLE_PORT_CONTENT_TYPE, ConsolePortFilter,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    BulkConsolePortResult, ConsolePortRecord, ConsolePortRepository, NewConsolePort,
    UpdateConsolePort,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_strings, parse_csv_uuids};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::errors::AppError;

use super::super::{InventoryListEnvelope, parse_optional_uuid, parse_required_string, parse_uuid};

/// Query parameters for console port listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ConsolePortListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub device_id: Option<String>,
    pub module_id: Option<String>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
    pub mark_connected: Option<String>,
    pub cable_id: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ConsolePortCreatePayload {
    pub device_id: String,
    pub module_id: Option<String>,
    pub name: String,
    pub label: Option<String>,
    pub description: Option<String>,
    pub type_: Option<String>,
    pub speed: Option<i32>,
    pub mark_connected: Option<bool>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ConsolePortUpdatePayload {
    pub name: Option<String>,
    pub label: Option<String>,
    pub description: Option<String>,
    pub type_: Option<String>,
    pub speed: Option<i32>,
    pub mark_connected: Option<bool>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ConsolePortBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<ConsolePortCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ConsolePortResponse {
    pub id: Uuid,
    pub device_id: Uuid,
    pub module_id: Option<Uuid>,
    pub name: String,
    pub label: String,
    pub description: String,
    pub type_: Option<String>,
    pub speed: Option<i32>,
    pub mark_connected: bool,
    pub cable_id: Option<Uuid>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkConsolePortResponse {
    pub created: Vec<ConsolePortResponse>,
    pub errors: Vec<String>,
}

fn map_console_port(record: ConsolePortRecord) -> ConsolePortResponse {
    ConsolePortResponse {
        id: record.id,
        device_id: record.device_id,
        module_id: record.module_id,
        name: record.name,
        label: record.label,
        description: record.description,
        type_: record.type_,
        speed: record.speed,
        mark_connected: record.mark_connected,
        cable_id: record.cable_id,
    }
}

fn map_bulk_console_port_result(result: BulkConsolePortResult) -> BulkConsolePortResponse {
    BulkConsolePortResponse {
        created: result.created.into_iter().map(map_console_port).collect(),
        errors: result.errors,
    }
}

fn read_predicate(decision: InventoryReadVisibility) -> Result<VisibilityPredicate, AppError> {
    match decision {
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
    }
}

/// The typed Inventory row scope of one console-port read. The class is coarse,
/// so only the identity and the `dcim.consoleport` discriminator are
/// representable.
fn console_port_read_predicate(
    policy_context: &InventoryReadPolicyContext,
) -> Result<VisibilityPredicate, AppError> {
    read_predicate(policy_context.compile(CONSOLE_PORT_CONTENT_TYPE, &[])?)
}

/// List console ports.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/console-ports",
    tag = "inventory",
    params(ConsolePortListQuery),
    responses(
        (status = 200, description = "Console ports", body = InventoryListEnvelope<ConsolePortResponse>),
        (status = "4XX", description = "Console port list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Console port list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_console_ports(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ConsolePortListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let read_context = match resolve_inventory_read_context(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match console_port_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let device_id = match parse_csv_uuids(query.device_id.as_deref(), "device_id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let module_id = match parse_csv_uuids(query.module_id.as_deref(), "module_id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let cable_id = match parse_csv_uuids(query.cable_id.as_deref(), "cable_id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        CONSOLE_PORT_COLUMNS,
    ) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let filter = ConsolePortFilter {
        device_id,
        module_id,
        type_: parse_csv_strings(query.type_.as_deref()),
        mark_connected: parse_csv_strings(query.mark_connected.as_deref()),
        cable_id,
        search: piping_inventory_domain::shared::list_query::search_pattern(
            query.search.as_deref(),
        ),
        sort,
        visibility: (!visibility.is_always()).then_some(visibility),
    };

    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    match state
        .repositories
        .console_ports
        .list(filter, query.limit, query.offset)
        .await
    {
        Ok((records, total)) => {
            let items: Vec<ConsolePortResponse> =
                records.into_iter().map(map_console_port).collect();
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

/// Get a console port.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/console-ports/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Console port id"),
    ),
    responses(
        (status = 200, description = "Console port", body = ConsolePortResponse),
        (status = 404, description = "Console port not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Console port get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Console port get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_console_port(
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
    let visibility = match console_port_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .console_ports
        .get_visible_by_id(id, &visibility)
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_console_port(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Console port not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a console port.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/console-ports",
    tag = "inventory",
    request_body = ConsolePortCreatePayload,
    responses(
        (status = 201, description = "Console port created", body = ConsolePortResponse),
        (status = "4XX", description = "Console port create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Console port create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_console_port(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ConsolePortCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let name = match parse_required_string(&payload.name, "name") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let device_id = match parse_uuid(&payload.device_id, "device_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let module_id = match parse_optional_uuid(payload.module_id, "module_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let new_port = NewConsolePort {
        id: Uuid::now_v7(),
        device_id,
        module_id,
        name,
        label: payload.label,
        description: payload.description,
        type_: payload.type_,
        speed: payload.speed,
        mark_connected: payload.mark_connected,
    };

    match state
        .repositories
        .console_ports
        .create(
            &new_port,
            &mut MutationAccess::new(&state, &request_context),
        )
        .await
    {
        Ok(record) => (StatusCode::CREATED, Json(map_console_port(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a console port.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/console-ports/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Console port id"),
    ),
    request_body = ConsolePortUpdatePayload,
    responses(
        (status = 200, description = "Console port updated", body = ConsolePortResponse),
        (status = 404, description = "Console port not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Console port update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Console port update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_console_port(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<ConsolePortUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let changes = UpdateConsolePort {
        name: payload.name,
        label: payload.label,
        description: payload.description,
        type_: payload.type_,
        speed: payload.speed,
        mark_connected: payload.mark_connected,
    };

    match state
        .repositories
        .console_ports
        .update(
            id,
            &changes,
            &mut MutationAccess::new(&state, &request_context),
        )
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_console_port(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Console port not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a console port.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/console-ports/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Console port id"),
    ),
    responses(
        (status = 204, description = "Console port deleted"),
        (status = "4XX", description = "Console port delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Console port delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_console_port(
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
        .console_ports
        .delete(id, &mut MutationAccess::new(&state, &request_context))
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create console ports.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/console-ports/bulk",
    tag = "inventory",
    request_body = ConsolePortBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk console port create result", body = BulkConsolePortResponse),
        (status = "4XX", description = "Bulk console port create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk console port create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_console_ports(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ConsolePortBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let mut items = Vec::new();
    for (index, p) in payload.items.into_iter().enumerate() {
        let name = match parse_required_string(&p.name, "name") {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let device_id = match parse_uuid(&p.device_id, "device_id") {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let module_id = match parse_optional_uuid(p.module_id, "module_id") {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        items.push(NewConsolePort {
            id: Uuid::now_v7(),
            device_id,
            module_id,
            name,
            label: p.label,
            description: p.description,
            type_: p.type_,
            speed: p.speed,
            mark_connected: p.mark_connected,
        });
    }

    match state
        .repositories
        .console_ports
        .bulk_create(&items, &mut MutationAccess::new(&state, &request_context))
        .await
    {
        Ok(result) => (StatusCode::OK, Json(map_bulk_console_port_result(result))).into_response(),
        Err(error) => handle_app_error(error),
    }
}
