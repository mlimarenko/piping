//! IPAM roles REST routes — full CRUD + bulk.
//!
//! The shared prefix/VLAN role (distinct from DCIM device roles). Handlers never
//! run SQL directly; all persistence goes through `IpamRoleRepository` on
//! `AppState`. Reads are scoped by the caller's typed Inventory row predicate,
//! and every mutation is decided by the canonical authorizer inside the
//! repository's write transaction — no coarse Inventory preflight stands in for
//! a per-object decision.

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
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::derive_slug;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::ipam::ipam_role_repository::{
    IPAM_ROLE_COLUMNS, IPAM_ROLE_CONTENT_TYPE, IpamRoleListParams,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    BulkCreateResult, IpamRoleRecord, IpamRoleRepository, NewIpamRole, UpdateIpamRole,
};
use piping_inventory_domain::shared::list_query::SortSpec;
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{InventoryListEnvelope, parse_required_string, parse_uuid};

/// Query parameters for IPAM role listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct IpamRoleListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct IpamRoleCreatePayload {
    pub name: String,
    pub slug: Option<String>,
    pub weight: Option<i16>,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct IpamRoleUpdatePayload {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub weight: Option<i16>,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct IpamRoleBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<IpamRoleCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct IpamRoleResponse {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub slug: String,
    pub weight: i16,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkIpamRoleResponse {
    pub created: Vec<IpamRoleResponse>,
    pub errors: Vec<String>,
}

fn map_ipam_role(record: IpamRoleRecord) -> IpamRoleResponse {
    IpamRoleResponse {
        id: record.id,
        external_id: record.external_id,
        name: record.name,
        slug: record.slug,
        weight: record.weight,
        description: record.description,
        owner_id: record.owner_id,
        tags: record.tags,
    }
}

fn map_bulk_ipam_role_result(result: BulkCreateResult<IpamRoleRecord>) -> BulkIpamRoleResponse {
    BulkIpamRoleResponse {
        created: result.created.into_iter().map(map_ipam_role).collect(),
        errors: result.errors,
    }
}

fn resolve_slug(slug: Option<String>, name: &str) -> String {
    slug.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| derive_slug(name))
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `ipam.role` derives a coarse
/// public policy row and declares no attribute keys today; deriving keeps a
/// future typed key from being silently dropped from the read predicate.
fn declared_facets(token: &str) -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(token)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed Inventory row scope of one IPAM-role read. No applicable read grant
/// is refused like the native collections; a hidden row reads as missing.
async fn ipam_role_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(IPAM_ROLE_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(state, context, IPAM_ROLE_CONTENT_TYPE, &facets)
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// List IPAM roles.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/ipam_roles",
    tag = "inventory",
    params(IpamRoleListQuery),
    responses(
        (status = 200, description = "IPAM roles", body = InventoryListEnvelope<IpamRoleResponse>),
        (status = "4XX", description = "IPAM role list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "IPAM role list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_ipam_roles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<IpamRoleListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match ipam_role_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        IPAM_ROLE_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .ipam_roles
        .list(IpamRoleListParams {
            limit: query.limit,
            offset: query.offset,
            search: piping_inventory_domain::shared::list_query::search_pattern(
                query.search.as_deref(),
            ),
            sort,
            visibility: visibility.as_ref(),
        })
        .await
    {
        Ok((records, total)) => {
            let items: Vec<IpamRoleResponse> = records.into_iter().map(map_ipam_role).collect();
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

/// Get an IPAM role.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/ipam_roles/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "IPAM role id"),
    ),
    responses(
        (status = 200, description = "IPAM role", body = IpamRoleResponse),
        (status = 404, description = "IPAM role not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "IPAM role get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "IPAM role get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_ipam_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match ipam_role_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .ipam_roles
        .get_by_id(id, visibility.as_ref())
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_ipam_role(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("IPAM role not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create an IPAM role.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/ipam_roles",
    tag = "inventory",
    request_body = IpamRoleCreatePayload,
    responses(
        (status = 201, description = "IPAM role created", body = IpamRoleResponse),
        (status = "4XX", description = "IPAM role create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "IPAM role create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_ipam_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<IpamRoleCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let name = match parse_required_string(&payload.name, "name") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let slug = resolve_slug(payload.slug, &name);

    let new_role = NewIpamRole {
        id: Uuid::now_v7(),
        name,
        slug,
        weight: payload.weight,
        description: payload.description,
        owner_id: None,
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .ipam_roles
        .create(&new_role, &mut access)
        .await
    {
        Ok(record) => (StatusCode::CREATED, Json(map_ipam_role(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update an IPAM role.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/ipam_roles/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "IPAM role id"),
    ),
    request_body = IpamRoleUpdatePayload,
    responses(
        (status = 200, description = "IPAM role updated", body = IpamRoleResponse),
        (status = 404, description = "IPAM role not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "IPAM role update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "IPAM role update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_ipam_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<IpamRoleUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let changes = UpdateIpamRole {
        name: payload.name,
        slug: payload.slug,
        weight: payload.weight,
        description: payload.description,
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .ipam_roles
        .update(id, &changes, &mut access)
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_ipam_role(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("IPAM role not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete an IPAM role.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/ipam_roles/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "IPAM role id"),
    ),
    responses(
        (status = 204, description = "IPAM role deleted"),
        (status = "4XX", description = "IPAM role delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "IPAM role delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_ipam_role(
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
    let mut access = MutationAccess::new(&state, &request_context);
    match state.repositories.ipam_roles.delete(id, &mut access).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}

/// Bulk-create IPAM roles.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/ipam_roles/bulk",
    tag = "inventory",
    request_body = IpamRoleBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk IPAM role create result", body = BulkIpamRoleResponse),
        (status = "4XX", description = "Bulk IPAM role create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk IPAM role create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_ipam_roles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<IpamRoleBulkCreatePayload>,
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
        let slug = resolve_slug(p.slug, &name);
        items.push(NewIpamRole {
            id: Uuid::now_v7(),
            name,
            slug,
            weight: p.weight,
            description: p.description,
            owner_id: None,
        });
    }

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .ipam_roles
        .bulk_create(&items, &mut access)
        .await
    {
        Ok(result) => (StatusCode::OK, Json(map_bulk_ipam_role_result(result))).into_response(),
        Err(error) => handle_app_error(error),
    }
}
