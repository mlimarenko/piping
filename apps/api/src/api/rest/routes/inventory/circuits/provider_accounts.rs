//! Provider Accounts REST routes — full CRUD + per-item bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `ProviderAccountRepository` on `AppState`. Reads are scoped by the caller's
//! typed Inventory row predicate, the hydrated `provider_name` label is scoped by
//! the referenced provider's own predicate, and every mutation is decided by the
//! canonical authorizer inside the repository's write transaction — no coarse
//! Inventory preflight stands in for a per-object decision.
//!
//! The payload owns `account`, `name`, `provider_id`, `description` and
//! `comments` only. `owner_id`, `tags`, the custom-field document and the import
//! watermark (`external_id`, `piping_synced_at`) are not in the request body and
//! are never rewritten. A single-object response is the stored row read back
//! inside the write transaction, with the canonical masked custom-field view; the
//! collection row carries no custom-field column. `account` stays free text.
//!
//! The port has no `bulk_create`: the bulk route runs the same per-item canonical
//! writer, so an allowed item survives a denied or conflicting sibling and a
//! denied item stores no row.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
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
use piping_inventory_domain::inventory::domain::ProviderAccount;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    PROVIDER_ACCOUNT_COLUMNS, PROVIDER_ACCOUNT_CONTENT_TYPE,
    PROVIDER_ACCOUNT_PROVIDER_CONTENT_TYPE, ProviderAccountListItem, ProviderAccountListParams,
    ProviderAccountRepository, ProviderAccountWrite, SortSpec, parse_csv_uuids,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;

use super::super::{
    BulkCreateRequest, BulkCreateResponse, InventoryListEnvelope,
    bump_host_config_cache_generation, mask_inventory_projection_page, masked_inventory_response,
    parse_required_string, parse_uuid, push_bulk_error, require_bulk_items,
};

super::super::impl_inventory_custom_fields!(ProviderAccount, "circuits.provideraccount");

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ProviderAccountListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub provider_id: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct ProviderAccountPayload {
    pub account: String,
    pub name: Option<String>,
    pub provider_id: String,
    pub description: Option<String>,
    pub comments: Option<String>,
}

/// Hydrated provider account list item — includes the provider name for the
/// collection list endpoint. The collection row has no owner, tags, custom fields
/// or derived counts.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ProviderAccountListItemResponse {
    pub id: Uuid,
    pub account: String,
    pub name: String,
    pub provider_id: Uuid,
    pub provider_name: Option<String>,
    pub description: String,
    pub comments: String,
}

fn map_provider_account_list_item(
    item: ProviderAccountListItem,
) -> ProviderAccountListItemResponse {
    let ProviderAccountListItem {
        record,
        provider_name,
    } = item;
    ProviderAccountListItemResponse {
        id: record.id,
        account: record.account,
        name: record.name,
        provider_id: record.provider_id,
        provider_name,
        description: record.description,
        comments: record.comments,
    }
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `circuits.provideraccount`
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

/// The typed Inventory row scope of one provider-account read. No applicable
/// read grant is refused like the native collections; a hidden row reads as
/// missing.
async fn provider_account_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(PROVIDER_ACCOUNT_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(
        state,
        context,
        PROVIDER_ACCOUNT_CONTENT_TYPE,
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

/// The provider label scope of one provider-account collection read. The label is
/// decided on the referenced provider's own typed predicate, derived from the
/// canonical association helper; no scope is inherited from the account rows and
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
        PROVIDER_ACCOUNT_PROVIDER_CONTENT_TYPE,
    )
    .await?;
    Ok((!predicate.is_always()).then_some(predicate))
}

/// The payload-owned columns of one request. `account` and `provider_id` are
/// required; `name`, `description` and `comments` are `NOT NULL` without a schema
/// default, so an omitted or explicit-`null` value is stored as the empty string
/// exactly as the DTO spells it.
fn provider_account_write(
    id: Uuid,
    payload: &ProviderAccountPayload,
) -> Result<ProviderAccountWrite, AppError> {
    Ok(ProviderAccountWrite {
        id,
        account: parse_required_string(&payload.account, "account")?,
        name: payload.name.clone().unwrap_or_default(),
        provider_id: parse_uuid(&payload.provider_id, "provider_id")?,
        description: payload.description.clone().unwrap_or_default(),
        comments: payload.comments.clone().unwrap_or_default(),
    })
}

/// List provider accounts.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/provider-accounts",
    operation_id = "list_inventory_provider_accounts",
    tag = "inventory",
    params(ProviderAccountListQuery),
    responses(
        (status = 200, description = "Provider accounts", body = InventoryListEnvelope<ProviderAccountListItemResponse>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_provider_accounts(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ProviderAccountListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match provider_account_read_visibility(&state, &request_context).await {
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
        PROVIDER_ACCOUNT_COLUMNS,
    ) {
        Ok(sort) => sort,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    match state
        .repositories
        .provider_accounts
        .list_hydrated(ProviderAccountListParams {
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
            let items: Vec<ProviderAccountListItemResponse> = records
                .into_iter()
                .map(map_provider_account_list_item)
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

/// Get a provider account.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/provider-accounts/{id}",
    operation_id = "get_inventory_provider_account",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Provider account ID"),
    ),
    responses(
        (status = 200, description = "Provider account", body = ProviderAccount),
        (status = 404, description = "Provider account not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_provider_account(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match provider_account_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let entity_id = match parse_uuid(&id, "provider_account_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .provider_accounts
        .get_by_id(entity_id, visibility.as_ref())
        .await
    {
        Ok(Some(item)) => masked_inventory_response(&state, StatusCode::OK, item).await,
        Ok(None) => handle_app_error(AppError::NotFound("Provider account not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a provider account.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/provider-accounts",
    operation_id = "create_inventory_provider_account",
    tag = "inventory",
    request_body = ProviderAccountPayload,
    responses(
        (status = 201, description = "Provider account created", body = ProviderAccount),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_provider_account(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ProviderAccountPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let new_account = match provider_account_write(Uuid::now_v7(), &payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .provider_accounts
        .create(&new_account, &mut access)
        .await
    {
        Ok(item) => {
            // The canonical writer committed this row inside its own transaction;
            // the retained cache invalidation therefore runs on the committed
            // fact, before the custom-field projection below, so a projection
            // failure cannot leave a committed row without its invalidation.
            bump_host_config_cache_generation(&state).await;
            masked_inventory_response(&state, StatusCode::CREATED, item).await
        }
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create provider accounts.
///
/// The batch is not atomic: every item runs the canonical writer in its own
/// transaction with its own authority decision and reference check, so an
/// authorized sibling keeps its row while a denied, conflicting or invalid item
/// reports its own indexed outcome.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/provider-accounts/bulk",
    operation_id = "bulk_create_inventory_provider_accounts",
    tag = "inventory",
    request_body = BulkCreateRequest<ProviderAccountPayload>,
    responses(
        (status = 200, description = "Bulk provider account create result", body = BulkCreateResponse<ProviderAccount>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_provider_accounts(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<ProviderAccountPayload>>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };

    let mut created = Vec::new();
    let mut errors = Vec::new();

    for (index, payload) in items.into_iter().enumerate() {
        let new_account = match provider_account_write(Uuid::now_v7(), &payload) {
            Ok(value) => value,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        let mut access = MutationAccess::new(&state, &request_context);
        match state
            .repositories
            .provider_accounts
            .create(&new_account, &mut access)
            .await
        {
            Ok(item) => created.push(item),
            Err(error) => push_bulk_error(&mut errors, index, error),
        }
    }

    // Every allowed item has already committed in its own transaction. The
    // retained cache invalidation runs on that committed set, before the
    // custom-field projection below, so a later projection failure cannot skip
    // it. A batch with no committed row (all denied or invalid) bumps nothing,
    // and a repository error is never reported as a creation.
    if !created.is_empty() {
        bump_host_config_cache_generation(&state).await;
    }

    if let Err(error) = mask_inventory_projection_page(&state, &mut created).await {
        // The rows are already committed, so a projection failure must not read
        // as "nothing was created": report the committed ids and the per-item
        // outcomes instead of a bare server error.
        tracing::error!(%error, "Provider account bulk projection failed after writes");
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

/// Update a provider account.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/provider-accounts/{id}",
    operation_id = "update_inventory_provider_account",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Provider account ID"),
    ),
    request_body = ProviderAccountPayload,
    responses(
        (status = 200, description = "Provider account updated", body = ProviderAccount),
        (status = 404, description = "Provider account not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_provider_account(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<ProviderAccountPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let entity_id = match parse_uuid(&id, "provider_account_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let account = match provider_account_write(entity_id, &payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .provider_accounts
        .update(&account, &mut access)
        .await
    {
        Ok(Some(item)) => {
            // The canonical writer committed the payload inside its own
            // transaction; invalidate on that fact before the projection, so a
            // projection failure cannot leave the committed update uninvalidated.
            bump_host_config_cache_generation(&state).await;
            masked_inventory_response(&state, StatusCode::OK, item).await
        }
        Ok(None) => handle_app_error(AppError::NotFound("Provider account not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a provider account.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/provider-accounts/{id}",
    operation_id = "delete_inventory_provider_account",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Provider account ID"),
    ),
    responses(
        (status = 204, description = "Provider account deleted"),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_provider_account(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let entity_id = match parse_uuid(&id, "provider_account_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .provider_accounts
        .delete(entity_id, &mut access)
        .await
    {
        // The existing contract is kept: an authorized delete of an absent row
        // stays 404, and Delete authority is decided on the requested identity
        // before any lookup, so an unauthorized caller sees the same refusal for
        // a present and a missing id.
        Ok(0) => handle_app_error(AppError::NotFound("Provider account not found".to_string())),
        Ok(_) => {
            bump_host_config_cache_generation(&state).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}
