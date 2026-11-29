//! VRF REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `VrfRepository` on `AppState`. Reads are scoped by the caller's typed
//! Inventory row predicate, the hydrated tenant name is gated by the tenant
//! class's own read scope, and every mutation is decided by the canonical
//! authorizer inside the repository's write transaction. Import/export route
//! targets are surfaced as arrays of route-target ids and replaced atomically by
//! the repository.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    InventoryReadVisibility, resolve_inventory_read_context, resolve_typed_inventory_read_decision,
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
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::ipam::vrf_repository::{
    VRF_CONTENT_TYPE, VRF_TENANT_LABEL_CONTENT_TYPE, VrfLabelVisibility, VrfListParams,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    BulkCreateResult, NewVrf, UpdateVrf, VRF_COLUMNS, VrfListItem, VrfRecord, VrfRepository,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_strings, parse_csv_uuids};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{InventoryListEnvelope, parse_required_string, parse_uuid};

/// Query parameters for VRF listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct VrfListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub enforce_unique: Option<String>,
    pub tenant_id: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct VrfCreatePayload {
    pub name: String,
    pub rd: Option<String>,
    pub enforce_unique: Option<bool>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub import_targets: Option<Vec<Uuid>>,
    pub export_targets: Option<Vec<Uuid>>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct VrfUpdatePayload {
    pub name: Option<String>,
    pub rd: Option<String>,
    pub enforce_unique: Option<bool>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub import_targets: Option<Vec<Uuid>>,
    pub export_targets: Option<Vec<Uuid>>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct VrfBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<VrfCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct VrfResponse {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub rd: Option<String>,
    pub enforce_unique: bool,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub import_targets: Vec<Uuid>,
    pub export_targets: Vec<Uuid>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
}

/// Hydrated VRF list item — extends `VrfResponse` with the tenant name for the
/// collection list endpoint.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct VrfListItemResponse {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub rd: Option<String>,
    pub enforce_unique: bool,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub tenant_name: Option<String>,
    pub import_targets: Vec<Uuid>,
    pub export_targets: Vec<Uuid>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkVrfResponse {
    pub created: Vec<VrfResponse>,
    pub errors: Vec<String>,
}

fn map_vrf_list_item(item: VrfListItem) -> VrfListItemResponse {
    let VrfListItem {
        record,
        tenant_name,
    } = item;
    VrfListItemResponse {
        id: record.id,
        external_id: record.external_id,
        name: record.name,
        rd: record.rd,
        enforce_unique: record.enforce_unique,
        description: record.description,
        comments: record.comments,
        tenant_id: record.tenant_id,
        tenant_name,
        import_targets: record.import_targets,
        export_targets: record.export_targets,
        owner_id: record.owner_id,
        tags: record.tags,
    }
}

fn map_vrf(record: VrfRecord) -> VrfResponse {
    VrfResponse {
        id: record.id,
        external_id: record.external_id,
        name: record.name,
        rd: record.rd,
        enforce_unique: record.enforce_unique,
        description: record.description,
        comments: record.comments,
        tenant_id: record.tenant_id,
        import_targets: record.import_targets,
        export_targets: record.export_targets,
        owner_id: record.owner_id,
        tags: record.tags,
    }
}

fn map_bulk_vrf_result(result: BulkCreateResult<VrfRecord>) -> BulkVrfResponse {
    BulkVrfResponse {
        created: result.created.into_iter().map(map_vrf).collect(),
        errors: result.errors,
    }
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `ipam.vrf` declares no
/// attribute keys today; deriving keeps a future typed key from being silently
/// dropped from the read predicate.
fn declared_facets(token: &str) -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(token)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed Inventory row scope of one VRF read. No applicable read grant is
/// refused like the native collections; a hidden row reads as missing.
async fn vrf_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(VRF_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(state, context, VRF_CONTENT_TYPE, &facets).await? {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// The tenant-label scope of one VRF collection read. The tenant class is
/// decided on its own through the canonical association helper, so a grant for a
/// VRF never renders a tenant name the caller cannot read. No grant stays the
/// constant `Never`.
#[derive(Default)]
struct VrfLabelScopes {
    tenant: Option<VisibilityPredicate>,
}

impl VrfLabelScopes {
    fn borrow(&self) -> VrfLabelVisibility<'_> {
        VrfLabelVisibility {
            tenant: self.tenant.as_ref(),
        }
    }
}

async fn vrf_label_scopes(
    state: &AppState,
    context: &RequestContext,
) -> Result<VrfLabelScopes, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let mut host_visibility = HostVisibility::default();
    let predicate = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        VRF_TENANT_LABEL_CONTENT_TYPE,
    )
    .await?;
    Ok(VrfLabelScopes {
        tenant: (!predicate.is_always()).then_some(predicate),
    })
}

/// List VRFs.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/vrfs",
    tag = "inventory",
    params(VrfListQuery),
    responses(
        (status = 200, description = "VRFs", body = InventoryListEnvelope<VrfListItemResponse>),
        (status = "4XX", description = "VRF list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "VRF list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_vrfs(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<VrfListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match vrf_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let labels = match vrf_label_scopes(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort =
        match SortSpec::parse_columns(query.sort.as_deref(), query.order.as_deref(), VRF_COLUMNS) {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    let tenant_ids = match parse_csv_uuids(query.tenant_id.as_deref(), "tenant_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let enforce_unique = parse_csv_strings(query.enforce_unique.as_deref());
    match state
        .repositories
        .vrfs
        .list(VrfListParams {
            limit: query.limit,
            offset: query.offset,
            enforce_unique: &enforce_unique,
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
            let items: Vec<VrfListItemResponse> =
                records.into_iter().map(map_vrf_list_item).collect();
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

/// Get a VRF.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/vrfs/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "VRF id"),
    ),
    responses(
        (status = 200, description = "VRF", body = VrfResponse),
        (status = 404, description = "VRF not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "VRF get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "VRF get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_vrf(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match vrf_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .vrfs
        .get_by_id(id, visibility.as_ref())
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_vrf(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("VRF not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

fn build_new_vrf(index: Option<usize>, payload: VrfCreatePayload) -> Result<NewVrf, AppError> {
    let context = |error: AppError| match index {
        Some(index) => AppError::Validation(format!("item {index}: {error:?}")),
        None => error,
    };
    let name = parse_required_string(&payload.name, "name").map_err(&context)?;
    Ok(NewVrf {
        id: Uuid::now_v7(),
        name,
        rd: payload.rd,
        enforce_unique: payload.enforce_unique.unwrap_or(false),
        description: payload.description,
        comments: payload.comments,
        tenant_id: payload.tenant_id,
        import_targets: payload.import_targets.unwrap_or_default(),
        export_targets: payload.export_targets.unwrap_or_default(),
        owner_id: None,
    })
}

/// Create a VRF.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/vrfs",
    tag = "inventory",
    request_body = VrfCreatePayload,
    responses(
        (status = 201, description = "VRF created", body = VrfResponse),
        (status = "4XX", description = "VRF create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "VRF create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_vrf(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<VrfCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let mut access = MutationAccess::new(&state, &request_context);
    let new_vrf = match build_new_vrf(None, payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    match state.repositories.vrfs.create(&new_vrf, &mut access).await {
        Ok(record) => (StatusCode::CREATED, Json(map_vrf(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a VRF.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/vrfs/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "VRF id"),
    ),
    request_body = VrfUpdatePayload,
    responses(
        (status = 200, description = "VRF updated", body = VrfResponse),
        (status = 404, description = "VRF not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "VRF update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "VRF update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_vrf(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<VrfUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let mut access = MutationAccess::new(&state, &request_context);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let changes = UpdateVrf {
        name: payload.name,
        rd: payload.rd,
        enforce_unique: payload.enforce_unique,
        description: payload.description,
        comments: payload.comments,
        tenant_id: payload.tenant_id,
        import_targets: payload.import_targets,
        export_targets: payload.export_targets,
    };

    match state
        .repositories
        .vrfs
        .update(id, &changes, &mut access)
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_vrf(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("VRF not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a VRF.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/vrfs/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "VRF id"),
    ),
    responses(
        (status = 204, description = "VRF deleted"),
        (status = "4XX", description = "VRF delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "VRF delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_vrf(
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
    match state.repositories.vrfs.delete(id, &mut access).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}

/// Bulk-create VRFs.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/vrfs/bulk",
    tag = "inventory",
    request_body = VrfBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk VRF create result", body = BulkVrfResponse),
        (status = "4XX", description = "Bulk VRF create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk VRF create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_vrfs(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<VrfBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    // The whole request is parsed and validated before the item transactions
    // start: a malformed item is a request error, not a partial result.
    let mut items = Vec::new();
    for (index, p) in payload.items.into_iter().enumerate() {
        match build_new_vrf(Some(index), p) {
            Ok(value) => items.push(value),
            Err(error) => return handle_app_error(error),
        }
    }

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .vrfs
        .bulk_create(&items, &mut access)
        .await
    {
        Ok(result) => (StatusCode::OK, Json(map_bulk_vrf_result(result))).into_response(),
        Err(error) => handle_app_error(error),
    }
}
