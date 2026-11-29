//! Aggregate REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `AggregateRepository` on `AppState`. Reads are scoped by the caller's typed
//! Inventory row predicate, the hydrated RIR and tenant names are each gated by
//! their own class's read scope, and every mutation is decided by the canonical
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
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::ipam::aggregate_repository::{
    AGGREGATE_CONTENT_TYPE, AGGREGATE_RIR_LABEL_CONTENT_TYPE, AGGREGATE_TENANT_LABEL_CONTENT_TYPE,
    AggregateLabelVisibility, AggregateListParams,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    AGGREGATE_COLUMNS, AggregateListItem, AggregateRecord, AggregateRepository, BulkCreateResult,
    NewAggregate, UpdateAggregate,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_uuids};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{InventoryListEnvelope, parse_uuid};

/// Query parameters for aggregate listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct AggregateListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub rir_id: Option<String>,
    pub tenant_id: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AggregateCreatePayload {
    pub prefix: String,
    pub rir_id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub date_added: Option<chrono::NaiveDate>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AggregateUpdatePayload {
    pub prefix: Option<String>,
    pub rir_id: Option<Uuid>,
    /// Pass `null` explicitly to clear the tenant association.
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    pub tenant_id: Option<Option<Uuid>>,
    /// Pass `null` explicitly to clear the added date.
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    pub date_added: Option<Option<chrono::NaiveDate>>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AggregateBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<AggregateCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AggregateResponse {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub prefix: String,
    pub rir_id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub date_added: Option<chrono::NaiveDate>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
}

/// Hydrated aggregate list item — extends `AggregateResponse` with the RIR and
/// tenant names for the collection list endpoint.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AggregateListItemResponse {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub prefix: String,
    pub rir_id: Uuid,
    pub rir_name: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub tenant_name: Option<String>,
    pub date_added: Option<chrono::NaiveDate>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkAggregateResponse {
    pub created: Vec<AggregateResponse>,
    pub errors: Vec<String>,
}

fn map_aggregate_list_item(item: AggregateListItem) -> AggregateListItemResponse {
    let AggregateListItem {
        record,
        rir_name,
        tenant_name,
    } = item;
    AggregateListItemResponse {
        id: record.id,
        external_id: record.external_id,
        prefix: record.prefix,
        rir_id: record.rir_id,
        rir_name,
        tenant_id: record.tenant_id,
        tenant_name,
        date_added: record.date_added,
        description: record.description,
        comments: record.comments,
        owner_id: record.owner_id,
        tags: record.tags,
    }
}

fn map_aggregate(record: AggregateRecord) -> AggregateResponse {
    AggregateResponse {
        id: record.id,
        external_id: record.external_id,
        prefix: record.prefix,
        rir_id: record.rir_id,
        tenant_id: record.tenant_id,
        date_added: record.date_added,
        description: record.description,
        comments: record.comments,
        owner_id: record.owner_id,
        tags: record.tags,
    }
}

fn map_bulk_aggregate_result(result: BulkCreateResult<AggregateRecord>) -> BulkAggregateResponse {
    BulkAggregateResponse {
        created: result.created.into_iter().map(map_aggregate).collect(),
        errors: result.errors,
    }
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `ipam.aggregate` declares no
/// attribute keys today; deriving keeps a future typed key from being silently
/// dropped from the read predicate.
fn declared_facets(token: &str) -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(token)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed Inventory row scope of one aggregate read. No applicable read grant
/// is refused like the native collections; a hidden row reads as missing.
async fn aggregate_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(AGGREGATE_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(state, context, AGGREGATE_CONTENT_TYPE, &facets)
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// The label scopes of one aggregate collection read. Each label class is
/// decided on its own through the canonical association helper, so a grant for
/// an aggregate never renders a RIR or tenant name the caller cannot read.
#[derive(Default)]
struct AggregateLabelScopes {
    rir: Option<VisibilityPredicate>,
    tenant: Option<VisibilityPredicate>,
}

impl AggregateLabelScopes {
    fn borrow(&self) -> AggregateLabelVisibility<'_> {
        AggregateLabelVisibility {
            rir: self.rir.as_ref(),
            tenant: self.tenant.as_ref(),
        }
    }
}

async fn aggregate_label_scopes(
    state: &AppState,
    context: &RequestContext,
) -> Result<AggregateLabelScopes, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let mut host_visibility = HostVisibility::default();
    let rir = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        AGGREGATE_RIR_LABEL_CONTENT_TYPE,
    )
    .await?;
    let tenant = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        AGGREGATE_TENANT_LABEL_CONTENT_TYPE,
    )
    .await?;
    Ok(AggregateLabelScopes {
        rir: (!rir.is_always()).then_some(rir),
        tenant: (!tenant.is_always()).then_some(tenant),
    })
}

/// List aggregates.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/aggregates",
    tag = "inventory",
    params(AggregateListQuery),
    responses(
        (status = 200, description = "Aggregates; the RIR and tenant names are null unless the caller may read that referenced row", body = InventoryListEnvelope<AggregateListItemResponse>),
        (status = "4XX", description = "Aggregate list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Aggregate list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_aggregates(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<AggregateListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match aggregate_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let labels = match aggregate_label_scopes(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        AGGREGATE_COLUMNS,
    ) {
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
    match state
        .repositories
        .aggregates
        .list(AggregateListParams {
            limit: query.limit,
            offset: query.offset,
            rir_ids: &rir_ids,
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
            let items: Vec<AggregateListItemResponse> =
                records.into_iter().map(map_aggregate_list_item).collect();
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

/// Get an aggregate.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/aggregates/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Aggregate id"),
    ),
    responses(
        (status = 200, description = "Aggregate; a row outside the caller's predicate is reported as not found", body = AggregateResponse),
        (status = 404, description = "Aggregate not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Aggregate get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Aggregate get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_aggregate(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match aggregate_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .aggregates
        .get_by_id(id, visibility.as_ref())
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_aggregate(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Aggregate not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// The candidate one payload describes. `prefix` stays the request's spelling:
/// the `cidr` column and the stored-row read-back decide what the API returns.
fn build_new_aggregate(payload: AggregateCreatePayload) -> NewAggregate {
    NewAggregate {
        id: Uuid::now_v7(),
        prefix: payload.prefix,
        rir_id: payload.rir_id,
        tenant_id: payload.tenant_id,
        date_added: payload.date_added,
        description: payload.description,
        comments: payload.comments,
        owner_id: None,
    }
}

/// Create an aggregate.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/aggregates",
    tag = "inventory",
    request_body = AggregateCreatePayload,
    responses(
        (status = 201, description = "Aggregate created", body = AggregateResponse),
        (status = "4XX", description = "Aggregate create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Aggregate create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_aggregate(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<AggregateCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let mut access = MutationAccess::new(&state, &request_context);
    let new_aggregate = build_new_aggregate(payload);

    match state
        .repositories
        .aggregates
        .create(&new_aggregate, &mut access)
        .await
    {
        Ok(record) => (StatusCode::CREATED, Json(map_aggregate(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update an aggregate.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/aggregates/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Aggregate id"),
    ),
    request_body = AggregateUpdatePayload,
    responses(
        (status = 200, description = "Aggregate updated", body = AggregateResponse),
        (status = 404, description = "Aggregate not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Aggregate update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Aggregate update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_aggregate(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<AggregateUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let mut access = MutationAccess::new(&state, &request_context);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let changes = UpdateAggregate {
        prefix: payload.prefix,
        rir_id: payload.rir_id,
        tenant_id: payload.tenant_id,
        date_added: payload.date_added,
        description: payload.description,
        comments: payload.comments,
    };

    match state
        .repositories
        .aggregates
        .update(id, &changes, &mut access)
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_aggregate(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Aggregate not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete an aggregate.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/aggregates/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Aggregate id"),
    ),
    responses(
        (status = 204, description = "Aggregate deleted"),
        (status = "4XX", description = "Aggregate delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Aggregate delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_aggregate(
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
    match state.repositories.aggregates.delete(id, &mut access).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}

/// Bulk-create aggregates.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/aggregates/bulk",
    tag = "inventory",
    request_body = AggregateBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk aggregate create result", body = BulkAggregateResponse),
        (status = "4XX", description = "Bulk aggregate create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk aggregate create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_aggregates(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<AggregateBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    // The whole request is deserialized before the item savepoints start: an
    // empty batch is a request error, not an empty partial result.
    let items: Vec<NewAggregate> = payload.items.into_iter().map(build_new_aggregate).collect();

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .aggregates
        .bulk_create(&items, &mut access)
        .await
    {
        Ok(result) => (StatusCode::OK, Json(map_bulk_aggregate_result(result))).into_response(),
        Err(error) => handle_app_error(error),
    }
}
