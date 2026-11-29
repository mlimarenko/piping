//! VLANs REST routes — full CRUD.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `VlanRepository` on `AppState`. Reads are scoped by the caller's typed
//! Inventory row predicate, the hydrated site and tenant names are gated by
//! their own classes' read scopes, and every mutation is decided by the
//! canonical authorizer inside the repository's write transaction — no coarse
//! Inventory preflight stands in for a per-object decision.
//!
//! `vid` is the row's stored `smallint` identifier, not a range membership or a
//! count: the payload writes it as given and the response returns it as stored.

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
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::ipam::vlan_repository::{
    VLAN_CONTENT_TYPE, VLAN_SITE_REFERENCE_CONTENT_TYPE, VLAN_TENANT_REFERENCE_CONTENT_TYPE,
    VlanLabelVisibility, VlanListParams,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    BulkCreateResult, NewVlan, UpdateVlan, VLAN_COLUMNS, VlanListItem, VlanRecord, VlanRepository,
};
use piping_inventory_domain::shared::list_query::{
    SortSpec, parse_csv_strings, parse_csv_uuids, parse_id_filter, search_pattern,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{InventoryListEnvelope, parse_optional_uuid, parse_required_string, parse_uuid};

/// Query parameters for VLAN listing — pagination, optional parent-FK filters,
/// optional `vid` exact match, multi-value status, and allowlisted sorting.
///
/// FK and `status` filters accept comma-separated values (`?site_id=a,b`) and
/// combine with AND across fields, `IN` within a field. `sort` is a stable
/// logical column key (`vid`, `name`, `status`, `site`, `tenant`); `order` is
/// `asc` (default) or `desc`. An unknown sort key or invalid order is rejected
/// with 400.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct VlanListQuery {
    /// Comma-separated resource UUIDs (maximum 100). An empty value matches no rows.
    pub ids: Option<String>,
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    /// Comma-separated site ids; matches any (`IN`).
    pub site_id: Option<String>,
    /// Comma-separated VLAN-group ids; matches any (`IN`).
    pub group_id: Option<String>,
    /// Optional VLAN id (`vid`) exact match.
    pub vid: Option<i32>,
    /// Comma-separated VLAN statuses; matches any (`IN`).
    pub status: Option<String>,
    /// Comma-separated tenant ids; matches any (`IN`).
    pub tenant_id: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    /// Logical sort column key (allowlisted; unknown keys are rejected).
    pub sort: Option<String>,
    /// Sort direction: `asc` (default) or `desc`.
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct VlanCreatePayload {
    pub vid: i32,
    pub name: String,
    pub status: Option<String>,
    pub site_id: Option<String>,
    pub group_id: Option<Uuid>,
    pub tenant_id: Option<String>,
    pub role_id: Option<Uuid>,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct VlanUpdatePayload {
    pub vid: Option<i32>,
    pub name: Option<String>,
    pub status: Option<String>,
    pub site_id: Option<String>,
    pub group_id: Option<Uuid>,
    pub tenant_id: Option<String>,
    pub role_id: Option<Uuid>,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct VlanBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<VlanCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct VlanResponse {
    pub id: Uuid,
    pub vid: i32,
    pub name: String,
    pub status: String,
    pub site_id: Option<Uuid>,
    pub group_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub description: Option<String>,
}

/// Hydrated VLAN list item — extends `VlanResponse` with site/tenant names for
/// the collection list endpoint, each rendered only while the caller may read
/// that referenced row.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct VlanListItemResponse {
    pub id: Uuid,
    pub vid: i32,
    pub name: String,
    pub status: String,
    pub site_id: Option<Uuid>,
    pub site_name: Option<String>,
    pub group_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub tenant_name: Option<String>,
    pub role_id: Option<Uuid>,
    pub description: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkVlanResponse {
    pub created: Vec<VlanResponse>,
    pub errors: Vec<String>,
}

fn map_vlan_list_item(item: VlanListItem) -> VlanListItemResponse {
    let VlanListItem {
        record,
        site_name,
        tenant_name,
    } = item;
    VlanListItemResponse {
        id: record.id,
        vid: record.vid,
        name: record.name,
        status: record.status,
        site_id: record.site_id,
        site_name,
        group_id: record.group_id,
        tenant_id: record.tenant_id,
        tenant_name,
        role_id: record.role_id,
        description: record.description,
    }
}

fn map_vlan(record: VlanRecord) -> VlanResponse {
    VlanResponse {
        id: record.id,
        vid: record.vid,
        name: record.name,
        status: record.status,
        site_id: record.site_id,
        group_id: record.group_id,
        tenant_id: record.tenant_id,
        role_id: record.role_id,
        description: record.description,
    }
}

fn map_bulk_vlan_result(result: BulkCreateResult<VlanRecord>) -> BulkVlanResponse {
    BulkVlanResponse {
        created: result.created.into_iter().map(map_vlan).collect(),
        errors: result.errors,
    }
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `ipam.vlan` declares no
/// attribute keys today; deriving keeps a future typed key from being silently
/// dropped from the read predicate.
fn declared_facets(token: &str) -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(token)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed Inventory row scope of one VLAN read. No applicable read grant is
/// refused like the native collections; a hidden row reads as missing.
async fn vlan_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(VLAN_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(state, context, VLAN_CONTENT_TYPE, &facets).await? {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// The site- and tenant-label scopes of one VLAN collection read. Each class is
/// decided on its own through the canonical association helper, so a grant for a
/// VLAN never renders a site or tenant name the caller cannot read. No grant for
/// a class stays the constant `Never`.
#[derive(Default)]
struct VlanLabelScopes {
    site: Option<VisibilityPredicate>,
    tenant: Option<VisibilityPredicate>,
}

impl VlanLabelScopes {
    fn borrow(&self) -> VlanLabelVisibility<'_> {
        VlanLabelVisibility {
            site: self.site.as_ref(),
            tenant: self.tenant.as_ref(),
        }
    }
}

async fn vlan_label_scopes(
    state: &AppState,
    context: &RequestContext,
) -> Result<VlanLabelScopes, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let mut host_visibility = HostVisibility::default();
    let site = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        VLAN_SITE_REFERENCE_CONTENT_TYPE,
    )
    .await?;
    let tenant = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        VLAN_TENANT_REFERENCE_CONTENT_TYPE,
    )
    .await?;
    Ok(VlanLabelScopes {
        site: (!site.is_always()).then_some(site),
        tenant: (!tenant.is_always()).then_some(tenant),
    })
}

/// List VLANs.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/vlans",
    tag = "inventory",
    params(VlanListQuery),
    responses(
        (status = 200, description = "VLANs", body = InventoryListEnvelope<VlanListItemResponse>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "VLAN list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "VLAN list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_vlans(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<VlanListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match vlan_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let labels = match vlan_label_scopes(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let ids = match parse_id_filter(query.ids.as_deref()) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let site_ids = match parse_csv_uuids(query.site_id.as_deref(), "site_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let group_ids = match parse_csv_uuids(query.group_id.as_deref(), "group_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let tenant_ids = match parse_csv_uuids(query.tenant_id.as_deref(), "tenant_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let status = parse_csv_strings(query.status.as_deref());
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        VLAN_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);

    match state
        .repositories
        .vlans
        .list(VlanListParams {
            limit: query.limit,
            offset: query.offset,
            ids,
            search: search_pattern(query.search.as_deref()),
            site_ids: &site_ids,
            group_ids: &group_ids,
            tenant_ids: &tenant_ids,
            vid: query.vid,
            status,
            sort,
            visibility: visibility.as_ref(),
            labels: labels.borrow(),
        })
        .await
    {
        Ok((records, total)) => {
            let items: Vec<VlanListItemResponse> =
                records.into_iter().map(map_vlan_list_item).collect();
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

/// Get a VLAN.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/vlans/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "VLAN ID"),
    ),
    responses(
        (status = 200, description = "VLAN", body = VlanResponse),
        (status = 404, description = "VLAN not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "VLAN get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "VLAN get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_vlan(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match vlan_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .vlans
        .get_by_id(id, visibility.as_ref())
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_vlan(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("VLAN not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// The candidate one create payload describes. The payload cannot set an owner,
/// a tag, a custom field or a QinQ role.
fn build_new_vlan(payload: VlanCreatePayload) -> Result<NewVlan, AppError> {
    Ok(NewVlan {
        id: Uuid::now_v7(),
        vid: payload.vid,
        name: parse_required_string(&payload.name, "name")?,
        status: payload.status,
        site_id: parse_optional_uuid(payload.site_id.clone(), "site_id")?,
        group_id: payload.group_id,
        tenant_id: parse_optional_uuid(payload.tenant_id.clone(), "tenant_id")?,
        role_id: payload.role_id,
        description: payload.description,
    })
}

/// Create a VLAN.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/vlans",
    tag = "inventory",
    request_body = VlanCreatePayload,
    responses(
        (status = 201, description = "VLAN created", body = VlanResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "VLAN create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "VLAN create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_vlan(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<VlanCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let new_vlan = match build_new_vlan(payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .vlans
        .create(&new_vlan, &mut access)
        .await
    {
        Ok(record) => (StatusCode::CREATED, Json(map_vlan(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a VLAN.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/vlans/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "VLAN ID"),
    ),
    request_body = VlanUpdatePayload,
    responses(
        (status = 200, description = "VLAN updated", body = VlanResponse),
        (status = 404, description = "VLAN not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "VLAN update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "VLAN update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_vlan(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<VlanUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let site_id = match parse_optional_uuid(payload.site_id.clone(), "site_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let tenant_id = match parse_optional_uuid(payload.tenant_id.clone(), "tenant_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let name = match payload.name.as_deref() {
        Some(name) => match parse_required_string(name, "name") {
            Ok(value) => Some(value),
            Err(error) => return handle_app_error(error),
        },
        None => None,
    };

    let changes = UpdateVlan {
        vid: payload.vid,
        name,
        status: payload.status,
        site_id,
        group_id: payload.group_id,
        tenant_id,
        role_id: payload.role_id,
        description: payload.description,
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .vlans
        .update(id, &changes, &mut access)
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_vlan(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("VLAN not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a VLAN.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/vlans/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "VLAN ID"),
    ),
    responses(
        (status = 204, description = "VLAN deleted"),
        (status = 409, description = "VLAN is still referenced", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "VLAN delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "VLAN delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_vlan(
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
    match state.repositories.vlans.delete(id, &mut access).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}

/// Bulk-create VLANs.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/vlans/bulk",
    tag = "inventory",
    request_body = VlanBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk VLAN create result", body = BulkVlanResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Bulk VLAN create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk VLAN create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_vlans(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<VlanBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    // The whole request is parsed before the item savepoints start: a malformed
    // item is a request error, not an empty partial result.
    let mut items = Vec::with_capacity(payload.items.len());
    for (index, p) in payload.items.into_iter().enumerate() {
        match build_new_vlan(p) {
            Ok(item) => items.push(item),
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        }
    }

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .vlans
        .bulk_create(&items, &mut access)
        .await
    {
        Ok(result) => (StatusCode::OK, Json(map_bulk_vlan_result(result))).into_response(),
        Err(error) => handle_app_error(error),
    }
}
