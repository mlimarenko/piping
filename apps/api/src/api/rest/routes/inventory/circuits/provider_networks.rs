//! Provider Networks REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `ProviderNetworkRepository` on `AppState`. Reads are scoped by the caller's
//! typed Inventory row predicate, the hydrated `provider_name` label is scoped by
//! the referenced provider's own predicate, and every mutation is decided by the
//! canonical authorizer inside the repository's write transaction — no coarse
//! Inventory preflight stands in for a per-object decision.
//!
//! The payload owns `name`, `provider_id`, `service_id`, `description` and
//! `comments` only. `owner_id`, `tags`, the custom-field document and the import
//! watermark (`external_id`, `piping_synced_at`) are not in the request body and
//! are never rewritten; the response is the stored row read back inside the write
//! transaction. The DTO carries no owner, tags, custom fields or derived counts,
//! and `service_id` stays free text.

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
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    NewProviderNetwork, PROVIDER_NETWORK_COLUMNS, PROVIDER_NETWORK_CONTENT_TYPE,
    PROVIDER_NETWORK_PROVIDER_CONTENT_TYPE, ProviderNetworkListItem, ProviderNetworkListParams,
    ProviderNetworkRecord, ProviderNetworkRepository, SortSpec, UpdateProviderNetwork,
    parse_csv_uuids,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;

use super::super::{InventoryListEnvelope, parse_optional_uuid, parse_required_string, parse_uuid};

/// Query parameters for provider network listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ProviderNetworkListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub provider_id: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ProviderNetworkCreatePayload {
    pub provider_id: String,
    pub name: String,
    pub service_id: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ProviderNetworkUpdatePayload {
    pub provider_id: Option<String>,
    pub name: Option<String>,
    pub service_id: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ProviderNetworkBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<ProviderNetworkCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ProviderNetworkResponse {
    pub id: Uuid,
    pub provider_id: Uuid,
    pub name: String,
    pub service_id: String,
    pub description: String,
    pub comments: String,
}

/// Hydrated provider network list item — extends the base response with the
/// provider name.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ProviderNetworkListItemResponse {
    pub id: Uuid,
    pub provider_id: Uuid,
    pub provider_name: Option<String>,
    pub name: String,
    pub service_id: String,
    pub description: String,
    pub comments: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkProviderNetworkResponse {
    pub created: Vec<ProviderNetworkResponse>,
    pub errors: Vec<String>,
}

fn map_provider_network_list_item(
    item: ProviderNetworkListItem,
) -> ProviderNetworkListItemResponse {
    let ProviderNetworkListItem {
        record,
        provider_name,
    } = item;
    ProviderNetworkListItemResponse {
        id: record.id,
        provider_id: record.provider_id,
        provider_name,
        name: record.name,
        service_id: record.service_id,
        description: record.description,
        comments: record.comments,
    }
}

fn map_provider_network(record: ProviderNetworkRecord) -> ProviderNetworkResponse {
    ProviderNetworkResponse {
        id: record.id,
        provider_id: record.provider_id,
        name: record.name,
        service_id: record.service_id,
        description: record.description,
        comments: record.comments,
    }
}

fn map_bulk_provider_network_result(
    result: piping_inventory_domain::inventory::infrastructure::persistence::repositories::bulk_insert::BulkCreateResult<ProviderNetworkRecord>,
) -> BulkProviderNetworkResponse {
    BulkProviderNetworkResponse {
        created: result
            .created
            .into_iter()
            .map(map_provider_network)
            .collect(),
        errors: result.errors,
    }
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `circuits.providernetwork`
/// derives a coarse public policy row and declares no attribute keys today;
/// deriving keeps a future typed key from being silently dropped from the read
/// predicate.
fn declared_facets(token: &str) -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(token)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed Inventory row scope of one provider-network read. No applicable
/// read grant is refused like the native collections; a hidden row reads as
/// missing.
async fn provider_network_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(PROVIDER_NETWORK_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(
        state,
        context,
        PROVIDER_NETWORK_CONTENT_TYPE,
        &facets,
    )
    .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// The provider label scope of one provider-network collection read. The label
/// is decided on the referenced provider's own typed predicate, derived from the
/// canonical association helper; no scope is inherited from the network rows and
/// a missing grant for the provider stays the constant `Never` (label withheld).
async fn provider_label_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let policy_context: InventoryReadPolicyContext =
        resolve_inventory_read_context(state, context).await?;
    let mut host_visibility = HostVisibility::default();
    let predicate = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        PROVIDER_NETWORK_PROVIDER_CONTENT_TYPE,
    )
    .await?;
    Ok((!predicate.is_always()).then_some(predicate))
}

/// List provider networks.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/provider-networks",
    tag = "inventory",
    params(ProviderNetworkListQuery),
    responses(
        (status = 200, description = "Provider Networks", body = InventoryListEnvelope<ProviderNetworkListItemResponse>),
        (status = "4XX", description = "Provider network list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Provider network list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_provider_networks(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ProviderNetworkListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match provider_network_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let provider_visibility = match provider_label_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let provider_ids = match parse_csv_uuids(query.provider_id.as_deref(), "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        PROVIDER_NETWORK_COLUMNS,
    ) {
        Ok(sort) => sort,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    match state
        .repositories
        .provider_networks
        .list_hydrated(ProviderNetworkListParams {
            limit: query.limit,
            offset: query.offset,
            provider_ids,
            search: piping_inventory_domain::shared::list_query::search_pattern(
                query.search.as_deref(),
            ),
            sort,
            visibility: visibility.as_ref(),
            provider_visibility: provider_visibility.as_ref(),
        })
        .await
    {
        Ok((records, total)) => {
            let items: Vec<ProviderNetworkListItemResponse> = records
                .into_iter()
                .map(map_provider_network_list_item)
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

/// Get a provider network.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/provider-networks/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Provider Network id"),
    ),
    responses(
        (status = 200, description = "Provider Network", body = ProviderNetworkResponse),
        (status = 404, description = "Provider Network not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Provider network get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Provider network get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_provider_network(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match provider_network_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .provider_networks
        .get_by_id(id, visibility.as_ref())
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_provider_network(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Provider Network not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a provider network.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/provider-networks",
    tag = "inventory",
    request_body = ProviderNetworkCreatePayload,
    responses(
        (status = 201, description = "Provider Network created", body = ProviderNetworkResponse),
        (status = "4XX", description = "Provider network create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Provider network create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_provider_network(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ProviderNetworkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let name = match parse_required_string(&payload.name, "name") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let provider_id = match parse_uuid(&payload.provider_id, "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let new_provider_network = NewProviderNetwork {
        id: Uuid::now_v7(),
        provider_id,
        name,
        service_id: payload.service_id,
        description: payload.description,
        comments: payload.comments,
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .provider_networks
        .create(&new_provider_network, &mut access)
        .await
    {
        Ok(record) => (StatusCode::CREATED, Json(map_provider_network(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a provider network.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/provider-networks/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Provider Network id"),
    ),
    request_body = ProviderNetworkUpdatePayload,
    responses(
        (status = 200, description = "Provider Network updated", body = ProviderNetworkResponse),
        (status = 404, description = "Provider Network not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Provider network update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Provider network update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_provider_network(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<ProviderNetworkUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let provider_id = match parse_optional_uuid(payload.provider_id.clone(), "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let changes = UpdateProviderNetwork {
        provider_id,
        name: payload.name,
        service_id: payload.service_id,
        description: payload.description,
        comments: payload.comments,
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .provider_networks
        .update(id, &changes, &mut access)
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_provider_network(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Provider Network not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a provider network.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/provider-networks/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Provider Network id"),
    ),
    responses(
        (status = 204, description = "Provider Network deleted"),
        (status = "4XX", description = "Provider network delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Provider network delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_provider_network(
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
    match state
        .repositories
        .provider_networks
        .delete(id, &mut access)
        .await
    {
        // The existing contract is kept: an authorized delete is 204 whether the
        // guard removed the row or it was already absent.
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}

/// Bulk-create provider networks.
///
/// Every candidate and its attached provider is decided before the first insert,
/// so an authority refusal rolls the whole batch back; a row conflict stays a
/// per-item error that reports its own outcome while its siblings persist.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/provider-networks/bulk",
    tag = "inventory",
    request_body = ProviderNetworkBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk provider network create result", body = BulkProviderNetworkResponse),
        (status = "4XX", description = "Bulk provider network create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk provider network create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_provider_networks(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ProviderNetworkBulkCreatePayload>,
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
        let provider_id = match parse_uuid(&p.provider_id, "provider_id") {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        items.push(NewProviderNetwork {
            id: Uuid::now_v7(),
            provider_id,
            name,
            service_id: p.service_id,
            description: p.description,
            comments: p.comments,
        });
    }

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .provider_networks
        .bulk_create(&items, &mut access)
        .await
    {
        Ok(result) => (
            StatusCode::OK,
            Json(map_bulk_provider_network_result(result)),
        )
            .into_response(),
        Err(error) => handle_app_error(error),
    }
}
