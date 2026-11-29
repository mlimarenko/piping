//! Provider (circuit provider) REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `ProviderRepository` on `AppState`. Reads are scoped by the caller's typed
//! Inventory row predicate, and every mutation is decided by the canonical
//! authorizer inside the repository's write transaction — no coarse Inventory
//! preflight stands in for a per-object decision.
//!
//! The payload owns `name`, `slug`, `description` and `comments` only. `owner_id`,
//! `tags`, the custom-field document and the import watermark
//! (`external_id`, `piping_synced_at`) are not in the request body and are never
//! rewritten; the response is the stored row read back inside the write
//! transaction, with the canonical masked custom-field view.
//!
//! The provider port has no `bulk_create`: the bulk route runs the same per-item
//! canonical writer, so an allowed item survives a denied or conflicting sibling
//! and a denied item stores no row.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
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
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::Provider;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    PROVIDER_COLUMNS, PROVIDER_CONTENT_TYPE, ProviderListParams, ProviderRepository, ProviderWrite,
    parse_csv_uuids,
};
use piping_inventory_domain::shared::list_query::SortSpec;
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;

use super::super::{
    BulkCreateRequest, BulkCreateResponse, InventoryListEnvelope,
    bump_host_config_cache_generation, masked_custom_fields, masked_custom_fields_page,
    parse_required_string, parse_uuid, push_bulk_error, require_bulk_items,
};

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ProviderListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    /// Optional CSV of ASN UUIDs linked via `circuits_provider_asns`.
    pub asn_id: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct ProviderPayload {
    pub name: String,
    pub slug: String,
    pub description: Option<String>,
    pub comments: Option<String>,
    /// Linked ASN UUIDs (`circuits_provider_asns`). Omit to keep existing links; pass `[]` to clear.
    pub asn_ids: Option<Vec<String>>,
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `circuits.provider` derives
/// a coarse public policy row and declares no attribute keys today; deriving
/// keeps a future typed key from being silently dropped from the read predicate.
fn declared_facets(token: &str) -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(token)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed Inventory row scope of one provider read. No applicable read grant
/// is refused like the native collections; a hidden row reads as missing.
async fn provider_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(PROVIDER_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(state, context, PROVIDER_CONTENT_TYPE, &facets)
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// The payload-owned columns of one request. `description` and `comments` are
/// `NOT NULL` without a schema default, so an omitted value is stored as the
/// empty string exactly as the request DTO spells it.
fn provider_write(id: Uuid, payload: &ProviderPayload) -> Result<ProviderWrite, AppError> {
    let asn_ids = match payload.asn_ids.as_ref() {
        Some(raw_ids) => Some(
            raw_ids
                .iter()
                .map(|raw| parse_uuid(raw, "asn_ids"))
                .collect::<Result<Vec<Uuid>, AppError>>()?,
        ),
        None => None,
    };
    Ok(ProviderWrite {
        id,
        name: parse_required_string(&payload.name, "name")?,
        slug: parse_required_string(&payload.slug, "slug")?,
        description: payload.description.clone().unwrap_or_default(),
        comments: payload.comments.clone().unwrap_or_default(),
        asn_ids,
    })
}

/// One masked provider: the stored custom-field map is replaced with the
/// canonical masked view, and the persisted column is never rewritten.
async fn mask_one(state: &AppState, mut provider: Provider) -> Result<Provider, AppError> {
    let raw = provider
        .custom_fields
        .clone()
        .unwrap_or(serde_json::Value::Null);
    provider.custom_fields =
        Some(masked_custom_fields(state, PROVIDER_CONTENT_TYPE, provider.id, &raw).await?);
    Ok(provider)
}

/// One batched canonical masking pass for the whole page or bulk batch: secret
/// values are never returned raw, and the stored column is untouched.
async fn mask_page(state: &AppState, items: &mut [Provider]) -> Result<(), AppError> {
    if items.is_empty() {
        return Ok(());
    }
    let values = items
        .iter()
        .map(|item| {
            (
                item.id,
                item.custom_fields
                    .clone()
                    .unwrap_or(serde_json::Value::Null),
            )
        })
        .collect();
    let masked = masked_custom_fields_page(state, PROVIDER_CONTENT_TYPE, values).await?;
    for (item, view) in items.iter_mut().zip(masked) {
        item.custom_fields = Some(view);
    }
    Ok(())
}

/// List circuit providers.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/providers",
    operation_id = "list_inventory_providers",
    tag = "inventory",
    params(ProviderListQuery),
    responses(
        (status = 200, description = "Providers", body = InventoryListEnvelope<Provider>),
        (status = "4XX", description = "Provider list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Provider list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_providers(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ProviderListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match provider_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        PROVIDER_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let asn_ids = match parse_csv_uuids(query.asn_id.as_deref(), "asn_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .providers
        .list_paginated(ProviderListParams {
            limit: query.limit,
            offset: query.offset,
            asn_id: asn_ids,
            search: piping_inventory_domain::shared::list_query::search_pattern(
                query.search.as_deref(),
            ),
            sort,
            visibility: visibility.as_ref(),
        })
        .await
    {
        Ok((mut items, total)) => match mask_page(&state, &mut items).await {
            Ok(()) => (
                StatusCode::OK,
                Json(InventoryListEnvelope {
                    items,
                    total,
                    limit: resolved_limit,
                    offset: resolved_offset,
                }),
            )
                .into_response(),
            Err(error) => handle_app_error(error),
        },
        Err(error) => handle_app_error(error),
    }
}

/// Get a circuit provider.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/providers/{id}",
    operation_id = "get_inventory_provider",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Provider ID"),
    ),
    responses(
        (status = 200, description = "Provider", body = Provider),
        (status = 404, description = "Provider not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Provider get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Provider get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_provider(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match provider_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let provider_id = match parse_uuid(&id, "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .providers
        .get_by_id(provider_id, visibility.as_ref())
        .await
    {
        Ok(Some(provider)) => match mask_one(&state, provider).await {
            Ok(body) => (StatusCode::OK, Json(body)).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Provider not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a circuit provider.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/providers",
    operation_id = "create_inventory_provider",
    tag = "inventory",
    request_body = ProviderPayload,
    responses(
        (status = 201, description = "Provider created", body = Provider),
        (status = "4XX", description = "Provider create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Provider create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_provider(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ProviderPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let new_provider = match provider_write(Uuid::now_v7(), &payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .providers
        .create(&new_provider, &mut access)
        .await
    {
        Ok(provider) => {
            // The canonical writer committed this row inside its own transaction;
            // the retained cache invalidation therefore runs on the committed
            // fact, before the projection below, so a masking failure cannot
            // leave a committed row without its invalidation.
            bump_host_config_cache_generation(&state).await;
            match mask_one(&state, provider).await {
                Ok(body) => (StatusCode::CREATED, Json(body)).into_response(),
                Err(error) => handle_app_error(error),
            }
        }
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create circuit providers.
///
/// The batch is not atomic: every item runs the canonical writer in its own
/// transaction, so an authorized sibling keeps its row while a denied,
/// conflicting or invalid item reports its own outcome.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/providers/bulk",
    operation_id = "bulk_create_inventory_providers",
    tag = "inventory",
    request_body = BulkCreateRequest<ProviderPayload>,
    responses(
        (status = 200, description = "Bulk provider create result", body = BulkCreateResponse<Provider>),
        (status = "4XX", description = "Bulk provider create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk provider create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_providers(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<ProviderPayload>>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };

    let mut created = Vec::new();
    let mut errors = Vec::new();

    for (index, payload) in items.into_iter().enumerate() {
        let new_provider = match provider_write(Uuid::now_v7(), &payload) {
            Ok(value) => value,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        let mut access = MutationAccess::new(&state, &request_context);
        match state
            .repositories
            .providers
            .create(&new_provider, &mut access)
            .await
        {
            Ok(provider) => created.push(provider),
            Err(error) => push_bulk_error(&mut errors, index, error),
        }
    }

    // Every allowed item has already committed in its own transaction. The
    // retained cache invalidation runs on that committed set, before the
    // projection below, so a later masking failure cannot skip it. A batch with
    // no committed row (all denied or invalid) bumps nothing, and a repository
    // error is never reported as a creation.
    if !created.is_empty() {
        bump_host_config_cache_generation(&state).await;
    }

    if let Err(error) = mask_page(&state, &mut created).await {
        // The rows are already committed, so a projection failure must not read
        // as "nothing was created": report the committed ids and the per-item
        // outcomes instead of a bare server error.
        tracing::error!(%error, "Provider bulk projection failed after writes");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": "Custom-field projection failed after bulk writes; created_ids are committed",
                "created_ids": created.iter().map(|item| item.id).collect::<Vec<_>>(),
                "errors": errors,
            })),
        )
            .into_response();
    }

    (StatusCode::OK, Json(BulkCreateResponse { created, errors })).into_response()
}

/// Update a circuit provider.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/providers/{id}",
    operation_id = "update_inventory_provider",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Provider ID"),
    ),
    request_body = ProviderPayload,
    responses(
        (status = 200, description = "Provider updated", body = Provider),
        (status = 404, description = "Provider not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Provider update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Provider update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_provider(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<ProviderPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let provider_id = match parse_uuid(&id, "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let provider = match provider_write(provider_id, &payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .providers
        .update(&provider, &mut access)
        .await
    {
        Ok(Some(provider)) => {
            // The canonical writer committed the payload inside its own
            // transaction; invalidate on that fact before the projection, so a
            // masking failure cannot leave the committed update uninvalidated.
            bump_host_config_cache_generation(&state).await;
            match mask_one(&state, provider).await {
                Ok(body) => (StatusCode::OK, Json(body)).into_response(),
                Err(error) => handle_app_error(error),
            }
        }
        Ok(None) => handle_app_error(AppError::NotFound("Provider not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a circuit provider.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/providers/{id}",
    operation_id = "delete_inventory_provider",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Provider ID"),
    ),
    responses(
        (status = 204, description = "Provider deleted"),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Provider delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Provider delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_provider(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let provider_id = match parse_uuid(&id, "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .providers
        .delete(provider_id, &mut access)
        .await
    {
        Ok(0) => handle_app_error(AppError::NotFound("Provider not found".to_string())),
        Ok(_) => {
            bump_host_config_cache_generation(&state).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}
