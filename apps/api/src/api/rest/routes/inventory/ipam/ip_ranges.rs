//! IP ranges REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `IpRangeRepository` on `AppState`. Reads are scoped by the caller's typed
//! Inventory row predicate, the hydrated VRF and tenant names are gated by their
//! own classes' read scopes, and every mutation is decided by the canonical
//! authorizer inside the repository's write transaction — no coarse Inventory
//! preflight stands in for a per-object decision.
//!
//! `start_address`/`end_address` are stored `inet` values and `size` is the
//! arithmetic address capacity PostgreSQL recomputes on every write. Size is not
//! a hidden child count, and `mark_utilized`/`mark_populated` are row flags: no
//! handler derives addresses or decides a range rule.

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
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::ipam::ip_range_repository::{
    IP_RANGE_CONTENT_TYPE, IP_RANGE_TENANT_REFERENCE_CONTENT_TYPE, IP_RANGE_VRF_REFERENCE_CONTENT_TYPE,
    IpRangeLabelVisibility, IpRangeListParams,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    BulkCreateResult, IP_RANGE_COLUMNS, IpRangeListItem, IpRangeRecord, IpRangeRepository,
    NewIpRange, UpdateIpRange, normalize_cidr, parse_csv_strings, parse_csv_uuids,
};
use piping_inventory_domain::shared::list_query::SortSpec;
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{InventoryListEnvelope, parse_required_string, parse_uuid};

/// Query parameters for IP range listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct IpRangeListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    /// CIDR prefix; when set, only ranges fully contained in this prefix are returned.
    pub parent_prefix: Option<String>,
    /// Comma-separated IP range statuses; matches any (`IN`).
    pub status: Option<String>,
    /// Comma-separated VRF ids; matches any (`IN`).
    pub vrf_id: Option<String>,
    /// Comma-separated tenant ids; matches any (`IN`).
    pub tenant_id: Option<String>,
    /// Comma-separated mark-utilized flags (`true,false`); matches any (`IN`).
    pub mark_utilized: Option<String>,
    /// Comma-separated mark-populated flags (`true,false`); matches any (`IN`).
    pub mark_populated: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct IpRangeCreatePayload {
    pub start_address: String,
    pub end_address: String,
    pub status: Option<String>,
    pub description: Option<String>,
    pub vrf_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub mark_utilized: Option<bool>,
    pub mark_populated: Option<bool>,
}

/// Update payload. Every field treats `null` as an omission: the payload has no
/// association clear, so an absent or `null` value keeps the stored column.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct IpRangeUpdatePayload {
    pub start_address: Option<String>,
    pub end_address: Option<String>,
    pub status: Option<String>,
    pub description: Option<String>,
    pub vrf_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub mark_utilized: Option<bool>,
    pub mark_populated: Option<bool>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct IpRangeBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<IpRangeCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct IpRangeResponse {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub start_address: String,
    pub end_address: String,
    pub size: i32,
    pub status: String,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub vrf_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub mark_utilized: bool,
    pub mark_populated: bool,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
}

/// Hydrated IP range list item — extends `IpRangeResponse` with the VRF and
/// tenant names for the collection list endpoint, each rendered only while the
/// caller may read that referenced row.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct IpRangeListItemResponse {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub start_address: String,
    pub end_address: String,
    pub size: i32,
    pub status: String,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub vrf_id: Option<Uuid>,
    pub vrf_name: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub tenant_name: Option<String>,
    pub role_id: Option<Uuid>,
    pub mark_utilized: bool,
    pub mark_populated: bool,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkIpRangeResponse {
    pub created: Vec<IpRangeResponse>,
    pub errors: Vec<String>,
}

fn map_ip_range_list_item(item: IpRangeListItem) -> IpRangeListItemResponse {
    let IpRangeListItem {
        record,
        vrf_name,
        tenant_name,
    } = item;
    IpRangeListItemResponse {
        id: record.id,
        external_id: record.external_id,
        start_address: record.start_address,
        end_address: record.end_address,
        size: record.size,
        status: record.status,
        description: record.description,
        comments: record.comments,
        vrf_id: record.vrf_id,
        vrf_name,
        tenant_id: record.tenant_id,
        tenant_name,
        role_id: record.role_id,
        mark_utilized: record.mark_utilized,
        mark_populated: record.mark_populated,
        owner_id: record.owner_id,
        tags: record.tags,
    }
}

fn map_ip_range(record: IpRangeRecord) -> IpRangeResponse {
    IpRangeResponse {
        id: record.id,
        external_id: record.external_id,
        start_address: record.start_address,
        end_address: record.end_address,
        size: record.size,
        status: record.status,
        description: record.description,
        comments: record.comments,
        vrf_id: record.vrf_id,
        tenant_id: record.tenant_id,
        role_id: record.role_id,
        mark_utilized: record.mark_utilized,
        mark_populated: record.mark_populated,
        owner_id: record.owner_id,
        tags: record.tags,
    }
}

fn map_bulk_ip_range_result(result: BulkCreateResult<IpRangeRecord>) -> BulkIpRangeResponse {
    BulkIpRangeResponse {
        created: result.created.into_iter().map(map_ip_range).collect(),
        errors: result.errors,
    }
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `ipam.iprange` declares no
/// attribute keys today; deriving keeps a future typed key from being silently
/// dropped from the read predicate.
fn declared_facets(token: &str) -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(token)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed Inventory row scope of one IP range read. No applicable read grant
/// is refused like the native collections; a hidden row reads as missing.
async fn ip_range_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(IP_RANGE_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(state, context, IP_RANGE_CONTENT_TYPE, &facets)
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// The VRF- and tenant-label scopes of one IP range collection read. Each class
/// is decided on its own through the canonical association helper, so a grant
/// for a range never renders a VRF or tenant name the caller cannot read. No
/// grant for a class stays the constant `Never`.
#[derive(Default)]
struct IpRangeLabelScopes {
    vrf: Option<VisibilityPredicate>,
    tenant: Option<VisibilityPredicate>,
}

impl IpRangeLabelScopes {
    fn borrow(&self) -> IpRangeLabelVisibility<'_> {
        IpRangeLabelVisibility {
            vrf: self.vrf.as_ref(),
            tenant: self.tenant.as_ref(),
        }
    }
}

async fn ip_range_label_scopes(
    state: &AppState,
    context: &RequestContext,
) -> Result<IpRangeLabelScopes, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let mut host_visibility = HostVisibility::default();
    let vrf = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        IP_RANGE_VRF_REFERENCE_CONTENT_TYPE,
    )
    .await?;
    let tenant = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        IP_RANGE_TENANT_REFERENCE_CONTENT_TYPE,
    )
    .await?;
    Ok(IpRangeLabelScopes {
        vrf: (!vrf.is_always()).then_some(vrf),
        tenant: (!tenant.is_always()).then_some(tenant),
    })
}

/// List IP ranges.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/ip_ranges",
    tag = "inventory",
    params(IpRangeListQuery),
    responses(
        (status = 200, description = "IP ranges", body = InventoryListEnvelope<IpRangeListItemResponse>),
        (status = "4XX", description = "IP range list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "IP range list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_ip_ranges(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<IpRangeListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match ip_range_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let labels = match ip_range_label_scopes(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let vrf_ids = match parse_csv_uuids(query.vrf_id.as_deref(), "vrf_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let tenant_ids = match parse_csv_uuids(query.tenant_id.as_deref(), "tenant_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let parent_prefix = match query
        .parent_prefix
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) => match normalize_cidr(value) {
            Ok(normalized) => Some(normalized),
            Err(error) => return handle_app_error(error),
        },
        None => None,
    };
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        IP_RANGE_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let statuses = parse_csv_strings(query.status.as_deref());
    let mark_utilized = parse_csv_strings(query.mark_utilized.as_deref());
    let mark_populated = parse_csv_strings(query.mark_populated.as_deref());

    match state
        .repositories
        .ip_ranges
        .list(IpRangeListParams {
            limit: query.limit,
            offset: query.offset,
            search: piping_inventory_domain::shared::list_query::search_pattern(
                query.search.as_deref(),
            ),
            parent_prefix,
            status: &statuses,
            vrf_ids: &vrf_ids,
            tenant_ids: &tenant_ids,
            mark_utilized: &mark_utilized,
            mark_populated: &mark_populated,
            sort,
            visibility: visibility.as_ref(),
            labels: labels.borrow(),
        })
        .await
    {
        Ok((records, total)) => {
            let items: Vec<IpRangeListItemResponse> =
                records.into_iter().map(map_ip_range_list_item).collect();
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

/// Get an IP range.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/ip_ranges/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "IP range id"),
    ),
    responses(
        (status = 200, description = "IP range", body = IpRangeResponse),
        (status = 404, description = "IP range not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "IP range get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "IP range get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_ip_range(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match ip_range_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .ip_ranges
        .get_by_id(id, visibility.as_ref())
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_ip_range(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("IP range not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// The candidate one payload describes. The route pins the owner to `None`: the
/// payload cannot set an owner.
fn build_new_ip_range(payload: IpRangeCreatePayload) -> Result<NewIpRange, AppError> {
    let start_address = parse_required_string(&payload.start_address, "start_address")?;
    let end_address = parse_required_string(&payload.end_address, "end_address")?;
    Ok(NewIpRange {
        id: Uuid::now_v7(),
        start_address,
        end_address,
        status: payload.status,
        description: payload.description,
        vrf_id: payload.vrf_id,
        tenant_id: payload.tenant_id,
        role_id: payload.role_id,
        mark_utilized: payload.mark_utilized,
        mark_populated: payload.mark_populated,
        owner_id: None,
    })
}

/// Create an IP range.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/ip_ranges",
    tag = "inventory",
    request_body = IpRangeCreatePayload,
    responses(
        (status = 201, description = "IP range created", body = IpRangeResponse),
        (status = "4XX", description = "IP range create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "IP range create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_ip_range(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<IpRangeCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let new_range = match build_new_ip_range(payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .ip_ranges
        .create(&new_range, &mut access)
        .await
    {
        Ok(record) => (StatusCode::CREATED, Json(map_ip_range(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update an IP range.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/ip_ranges/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "IP range id"),
    ),
    request_body = IpRangeUpdatePayload,
    responses(
        (status = 200, description = "IP range updated", body = IpRangeResponse),
        (status = 404, description = "IP range not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "IP range update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "IP range update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_ip_range(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<IpRangeUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let changes = UpdateIpRange {
        start_address: payload.start_address,
        end_address: payload.end_address,
        status: payload.status,
        description: payload.description,
        vrf_id: payload.vrf_id,
        tenant_id: payload.tenant_id,
        role_id: payload.role_id,
        mark_utilized: payload.mark_utilized,
        mark_populated: payload.mark_populated,
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .ip_ranges
        .update(id, &changes, &mut access)
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_ip_range(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("IP range not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete an IP range.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/ip_ranges/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "IP range id"),
    ),
    responses(
        (status = 204, description = "IP range deleted"),
        (status = "4XX", description = "IP range delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "IP range delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_ip_range(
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
    match state.repositories.ip_ranges.delete(id, &mut access).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}

/// Bulk-create IP ranges.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/ip_ranges/bulk",
    tag = "inventory",
    request_body = IpRangeBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk IP range create result", body = BulkIpRangeResponse),
        (status = "4XX", description = "Bulk IP range create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk IP range create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_ip_ranges(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<IpRangeBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    // The whole request is deserialized and validated before the item savepoints
    // start: a blank boundary is a request error, not an empty partial result.
    let mut items = Vec::with_capacity(payload.items.len());
    for (index, p) in payload.items.into_iter().enumerate() {
        match build_new_ip_range(p) {
            Ok(item) => items.push(item),
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        }
    }

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .ip_ranges
        .bulk_create(&items, &mut access)
        .await
    {
        Ok(result) => (StatusCode::OK, Json(map_bulk_ip_range_result(result))).into_response(),
        Err(error) => handle_app_error(error),
    }
}
