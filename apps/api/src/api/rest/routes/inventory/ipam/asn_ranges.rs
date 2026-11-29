//! ASN range REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `AsnRangeRepository` on `AppState`. Reads are scoped by the caller's typed
//! Inventory row predicate, and every mutation is decided by the canonical
//! authorizer inside the repository's write transaction — no coarse Inventory
//! preflight stands in for a per-object decision.
//!
//! Route base: `/api/v1/inventory/asn-ranges` (kebab-case per convention).
//!
//! `start` and `end` are the row's stored numeric boundaries, not a child
//! membership or a count: the payload writes them as given and the response
//! returns them as stored.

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
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::ipam::asn_range_repository::{
    ASN_RANGE_CONTENT_TYPE, AsnRangeListParams,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::derive_slug;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    ASN_RANGE_COLUMNS, AsnRangeRecord, AsnRangeRepository, BulkCreateResult, NewAsnRange,
    UpdateAsnRange,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_uuids};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{InventoryListEnvelope, parse_required_string, parse_uuid};

/// Query parameters for ASN range listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct AsnRangeListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub rir_id: Option<String>,
    pub tenant_id: Option<String>,
    pub owner_id: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AsnRangeCreatePayload {
    pub name: String,
    pub slug: Option<String>,
    pub rir_id: Uuid,
    pub start: i64,
    pub end: i64,
    pub tenant_id: Option<Uuid>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AsnRangeUpdatePayload {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub rir_id: Option<Uuid>,
    pub start: Option<i64>,
    pub end: Option<i64>,
    /// Pass `null` explicitly to clear the tenant association.
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    pub tenant_id: Option<Option<Uuid>>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AsnRangeBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<AsnRangeCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AsnRangeResponse {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub rir_id: Uuid,
    pub start: i64,
    pub end: i64,
    pub tenant_id: Option<Uuid>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Uuid>,
    pub owner_name: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkAsnRangeResponse {
    pub created: Vec<AsnRangeResponse>,
    pub errors: Vec<String>,
}

fn map_asn_range(record: AsnRangeRecord) -> AsnRangeResponse {
    AsnRangeResponse {
        id: record.id,
        name: record.name,
        slug: record.slug,
        rir_id: record.rir_id,
        start: record.start,
        end: record.end,
        tenant_id: record.tenant_id,
        description: record.description,
        comments: record.comments,
        owner_id: record.owner_id,
        owner_name: record.owner_name,
    }
}

fn map_bulk_asn_range_result(result: BulkCreateResult<AsnRangeRecord>) -> BulkAsnRangeResponse {
    BulkAsnRangeResponse {
        created: result.created.into_iter().map(map_asn_range).collect(),
        errors: result.errors,
    }
}

fn resolve_slug(slug: Option<String>, name: &str) -> String {
    slug.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| derive_slug(name))
}

/// The typed Inventory row scope of one ASN range read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
///
/// The facets are derived from the canonical content-type registry rather than
/// restated here: `ipam.asnrange` declares no attribute keys today, and deriving
/// keeps a future typed key from being silently dropped from the read predicate.
async fn asn_range_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets: Vec<Facet> = content_type::inventory_type_attribute_keys(ASN_RANGE_CONTENT_TYPE)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect();
    match resolve_typed_inventory_read_decision(state, context, ASN_RANGE_CONTENT_TYPE, &facets)
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// List ASN ranges.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/asn-ranges",
    tag = "inventory",
    params(AsnRangeListQuery),
    responses(
        (status = 200, description = "ASN ranges", body = InventoryListEnvelope<AsnRangeResponse>),
        (status = "4XX", description = "ASN range list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "ASN range list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_asn_ranges(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<AsnRangeListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match asn_range_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let rir_ids = match parse_csv_uuids(query.rir_id.as_deref(), "rir_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let tenant_ids = match parse_csv_uuids(query.tenant_id.as_deref(), "tenant_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let owner_ids = match parse_csv_uuids(query.owner_id.as_deref(), "owner_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        ASN_RANGE_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .asn_ranges
        .list(AsnRangeListParams {
            rir_ids: &rir_ids,
            tenant_ids: &tenant_ids,
            owner_ids: &owner_ids,
            search: piping_inventory_domain::shared::list_query::search_pattern(
                query.search.as_deref(),
            ),
            limit: query.limit,
            offset: query.offset,
            sort,
            visibility: visibility.as_ref(),
        })
        .await
    {
        Ok((records, total)) => {
            let items: Vec<AsnRangeResponse> = records.into_iter().map(map_asn_range).collect();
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

/// Get an ASN range.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/asn-ranges/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "ASN range id"),
    ),
    responses(
        (status = 200, description = "ASN range", body = AsnRangeResponse),
        (status = 404, description = "ASN range not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "ASN range get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "ASN range get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_asn_range(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match asn_range_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .asn_ranges
        .get_by_id(id, visibility.as_ref())
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_asn_range(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("ASN range not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// The candidate one payload describes. The route pins the owner to `None`: the
/// payload cannot set an owner.
fn build_new_asn_range(payload: AsnRangeCreatePayload, name: String) -> NewAsnRange {
    let slug = resolve_slug(payload.slug, &name);
    NewAsnRange {
        id: Uuid::now_v7(),
        name,
        slug,
        rir_id: payload.rir_id,
        start: payload.start,
        end: payload.end,
        tenant_id: payload.tenant_id,
        description: payload.description,
        comments: payload.comments,
        owner_id: None,
    }
}

/// Create an ASN range.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/asn-ranges",
    tag = "inventory",
    request_body = AsnRangeCreatePayload,
    responses(
        (status = 201, description = "ASN range created", body = AsnRangeResponse),
        (status = "4XX", description = "ASN range create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "ASN range create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_asn_range(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<AsnRangeCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let name = match parse_required_string(&payload.name, "name") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let new_asn_range = build_new_asn_range(payload, name);

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .asn_ranges
        .create(&new_asn_range, &mut access)
        .await
    {
        Ok(record) => (StatusCode::CREATED, Json(map_asn_range(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update an ASN range.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/asn-ranges/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "ASN range id"),
    ),
    request_body = AsnRangeUpdatePayload,
    responses(
        (status = 200, description = "ASN range updated", body = AsnRangeResponse),
        (status = 404, description = "ASN range not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "ASN range update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "ASN range update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_asn_range(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<AsnRangeUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let changes = UpdateAsnRange {
        name: payload.name,
        slug: payload.slug,
        rir_id: payload.rir_id,
        start: payload.start,
        end: payload.end,
        tenant_id: payload.tenant_id,
        description: payload.description,
        comments: payload.comments,
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .asn_ranges
        .update(id, &changes, &mut access)
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_asn_range(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("ASN range not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete an ASN range.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/asn-ranges/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "ASN range id"),
    ),
    responses(
        (status = 204, description = "ASN range deleted"),
        (status = "4XX", description = "ASN range delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "ASN range delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_asn_range(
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
    match state.repositories.asn_ranges.delete(id, &mut access).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}

/// Bulk-create ASN ranges.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/asn-ranges/bulk",
    tag = "inventory",
    request_body = AsnRangeBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk ASN range create result", body = BulkAsnRangeResponse),
        (status = "4XX", description = "Bulk ASN range create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk ASN range create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_asn_ranges(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<AsnRangeBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    // The whole request is deserialized before the item savepoints start: an
    // empty batch is a request error, not an empty partial result.
    let mut items = Vec::with_capacity(payload.items.len());
    for (index, item) in payload.items.into_iter().enumerate() {
        let name = match parse_required_string(&item.name, "name") {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        items.push(build_new_asn_range(item, name));
    }

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .asn_ranges
        .bulk_create(&items, &mut access)
        .await
    {
        Ok(result) => (StatusCode::OK, Json(map_bulk_asn_range_result(result))).into_response(),
        Err(error) => handle_app_error(error),
    }
}
