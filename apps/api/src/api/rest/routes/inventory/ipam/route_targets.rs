//! Route target REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `RouteTargetRepository` on `AppState`. Reads are scoped by the caller's typed
//! Inventory row predicate, the hydrated tenant name is gated by the tenant
//! class's own read scope, and every mutation is decided by the canonical
//! authorizer inside the repository's write transaction — no coarse Inventory
//! preflight stands in for a per-object decision.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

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
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::ipam::route_target_repository::{
    ROUTE_TARGET_CONTENT_TYPE, ROUTE_TARGET_TENANT_LABEL_CONTENT_TYPE, RouteTargetLabelVisibility,
    RouteTargetListParams,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    BulkCreateResult, NewRouteTarget, ROUTE_TARGET_COLUMNS, RouteTargetListItem,
    RouteTargetRecord, RouteTargetRepository, UpdateRouteTarget,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_uuids};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{InventoryListEnvelope, parse_required_string, parse_uuid};

/// Query parameters for route target listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct RouteTargetListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub tenant_id: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RouteTargetCreatePayload {
    pub name: String,
    pub description: Option<String>,
    pub tenant_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RouteTargetUpdatePayload {
    pub name: Option<String>,
    pub description: Option<String>,
    pub tenant_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RouteTargetBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<RouteTargetCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RouteTargetResponse {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub description: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
}

/// Hydrated route target list item — extends `RouteTargetResponse` with the
/// tenant name for the collection list endpoint.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RouteTargetListItemResponse {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub description: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub tenant_name: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkRouteTargetResponse {
    pub created: Vec<RouteTargetResponse>,
    pub errors: Vec<String>,
}

fn map_route_target_list_item(item: RouteTargetListItem) -> RouteTargetListItemResponse {
    let RouteTargetListItem {
        record,
        tenant_name,
    } = item;
    RouteTargetListItemResponse {
        id: record.id,
        external_id: record.external_id,
        name: record.name,
        description: record.description,
        tenant_id: record.tenant_id,
        tenant_name,
        owner_id: record.owner_id,
        tags: record.tags,
    }
}

fn map_route_target(record: RouteTargetRecord) -> RouteTargetResponse {
    RouteTargetResponse {
        id: record.id,
        external_id: record.external_id,
        name: record.name,
        description: record.description,
        tenant_id: record.tenant_id,
        owner_id: record.owner_id,
        tags: record.tags,
    }
}

fn map_bulk_route_target_result(
    result: BulkCreateResult<RouteTargetRecord>,
) -> BulkRouteTargetResponse {
    BulkRouteTargetResponse {
        created: result.created.into_iter().map(map_route_target).collect(),
        errors: result.errors,
    }
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `ipam.routetarget` declares
/// no attribute keys today; deriving keeps a future typed key from being
/// silently dropped from the read predicate.
fn declared_facets(token: &str) -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(token)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed Inventory row scope of one route-target read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
async fn route_target_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(ROUTE_TARGET_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(state, context, ROUTE_TARGET_CONTENT_TYPE, &facets)
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// The tenant-label scope of one route-target collection read. The tenant class
/// is decided on its own through the canonical association helper, so a grant
/// for a route target never renders a tenant name the caller cannot read. No
/// tenant grant stays the constant `Never`.
#[derive(Default)]
struct RouteTargetLabelScopes {
    tenant: Option<VisibilityPredicate>,
}

impl RouteTargetLabelScopes {
    fn borrow(&self) -> RouteTargetLabelVisibility<'_> {
        RouteTargetLabelVisibility {
            tenant: self.tenant.as_ref(),
        }
    }
}

async fn route_target_label_scopes(
    state: &AppState,
    context: &RequestContext,
) -> Result<RouteTargetLabelScopes, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let mut host_visibility = HostVisibility::default();
    let predicate = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        ROUTE_TARGET_TENANT_LABEL_CONTENT_TYPE,
    )
    .await?;
    Ok(RouteTargetLabelScopes {
        tenant: (!predicate.is_always()).then_some(predicate),
    })
}

/// List route targets.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/route_targets",
    tag = "inventory",
    params(RouteTargetListQuery),
    responses(
        (status = 200, description = "Route targets", body = InventoryListEnvelope<RouteTargetListItemResponse>),
        (status = "4XX", description = "Route target list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Route target list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_route_targets(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<RouteTargetListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match route_target_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let labels = match route_target_label_scopes(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        ROUTE_TARGET_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let tenant_ids = match parse_csv_uuids(query.tenant_id.as_deref(), "tenant_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .route_targets
        .list(RouteTargetListParams {
            limit: query.limit,
            offset: query.offset,
            tenant_ids: &tenant_ids,
            search: piping_inventory_domain::shared::list_query::search_pattern(
                query.search.as_deref(),
            ),
            sort,
            visibility: visibility.as_ref(),
            labels: labels.borrow(),
        })
        .await
    {
        Ok((records, total)) => {
            let items: Vec<RouteTargetListItemResponse> = records
                .into_iter()
                .map(map_route_target_list_item)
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

/// Get a route target.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/route_targets/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Route target id"),
    ),
    responses(
        (status = 200, description = "Route target", body = RouteTargetResponse),
        (status = 404, description = "Route target not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Route target get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Route target get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_route_target(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match route_target_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .route_targets
        .get_by_id(id, visibility.as_ref())
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_route_target(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Route target not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

fn build_new_route_target(
    index: Option<usize>,
    payload: RouteTargetCreatePayload,
) -> Result<NewRouteTarget, AppError> {
    let context = |error: AppError| match index {
        Some(index) => AppError::Validation(format!("item {index}: {error:?}")),
        None => error,
    };
    let name = parse_required_string(&payload.name, "name").map_err(&context)?;
    Ok(NewRouteTarget {
        id: Uuid::now_v7(),
        name,
        description: payload.description,
        tenant_id: payload.tenant_id,
        owner_id: None,
    })
}

/// Create a route target.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/route_targets",
    tag = "inventory",
    request_body = RouteTargetCreatePayload,
    responses(
        (status = 201, description = "Route target created", body = RouteTargetResponse),
        (status = "4XX", description = "Route target create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Route target create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_route_target(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<RouteTargetCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let mut access = MutationAccess::new(&state, &request_context);
    let new_target = match build_new_route_target(None, payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    match state
        .repositories
        .route_targets
        .create(&new_target, &mut access)
        .await
    {
        Ok(record) => (StatusCode::CREATED, Json(map_route_target(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a route target.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/route_targets/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Route target id"),
    ),
    request_body = RouteTargetUpdatePayload,
    responses(
        (status = 200, description = "Route target updated", body = RouteTargetResponse),
        (status = 404, description = "Route target not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Route target update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Route target update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_route_target(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<RouteTargetUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let mut access = MutationAccess::new(&state, &request_context);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let changes = UpdateRouteTarget {
        name: payload.name,
        description: payload.description,
        tenant_id: payload.tenant_id,
    };

    match state
        .repositories
        .route_targets
        .update(id, &changes, &mut access)
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_route_target(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Route target not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a route target.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/route_targets/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Route target id"),
    ),
    responses(
        (status = 204, description = "Route target deleted"),
        (status = "4XX", description = "Route target delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Route target delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_route_target(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let mut access = MutationAccess::new(&state, &request_context);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .route_targets
        .delete(id, &mut access)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}

/// Bulk-create route targets.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/route_targets/bulk",
    tag = "inventory",
    request_body = RouteTargetBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk route target create result", body = BulkRouteTargetResponse),
        (status = "4XX", description = "Bulk route target create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk route target create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_route_targets(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<RouteTargetBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    // The whole request is parsed and validated before the item savepoints
    // start: a malformed item is a request error, not a partial result.
    let mut items = Vec::new();
    for (index, p) in payload.items.into_iter().enumerate() {
        match build_new_route_target(Some(index), p) {
            Ok(value) => items.push(value),
            Err(error) => return handle_app_error(error),
        }
    }

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .route_targets
        .bulk_create(&items, &mut access)
        .await
    {
        Ok(result) => (StatusCode::OK, Json(map_bulk_route_target_result(result))).into_response(),
        Err(error) => handle_app_error(error),
    }
}
