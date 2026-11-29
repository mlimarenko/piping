//! Virtual Circuit REST routes — full CRUD + per-item bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `VirtualCircuitRepository` on `AppState`. Reads are scoped by the caller's
//! typed Inventory row predicate, each hydrated reference label
//! (`provider_network_name`, `type_name`, `provider_account_name`, `tenant_name`)
//! is scoped by the referenced class's own predicate, and every mutation is
//! decided by the canonical authorizer inside the repository's write
//! transaction — no coarse Inventory preflight stands in for a per-object
//! decision.
//!
//! The payload owns `cid`, `status`, `provider_network_id`, `type_id`,
//! `provider_account_id`, `tenant_id`, `description` and `comments` only.
//! `owner_id`, `tags`, the custom-field document and the import watermark
//! (`external_id`, `piping_synced_at`) are not in the request body and are never
//! rewritten. A single-object response is the stored row read back inside the
//! write transaction, with the canonical masked custom-field view; the
//! collection row carries no custom-field column.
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
use piping_inventory_domain::inventory::domain::VirtualCircuit;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    VIRTUAL_CIRCUIT_COLUMNS, VIRTUAL_CIRCUIT_CONTENT_TYPE,
    VIRTUAL_CIRCUIT_PROVIDER_ACCOUNT_CONTENT_TYPE, VIRTUAL_CIRCUIT_PROVIDER_NETWORK_CONTENT_TYPE,
    VIRTUAL_CIRCUIT_TENANT_CONTENT_TYPE, VIRTUAL_CIRCUIT_TYPE_CONTENT_TYPE,
    VirtualCircuitLabelVisibility, VirtualCircuitListItem, VirtualCircuitListParams,
    VirtualCircuitRepository, VirtualCircuitWrite,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_strings, parse_csv_uuids};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;

use super::super::{
    BulkCreateRequest, BulkCreateResponse, InventoryListEnvelope,
    bump_host_config_cache_generation, mask_inventory_projection_page, masked_inventory_response,
    parse_optional_uuid, parse_required_string, parse_uuid, push_bulk_error, require_bulk_items,
};

super::super::impl_inventory_custom_fields!(VirtualCircuit, "circuits.virtualcircuit");

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct VirtualCircuitListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub status: Option<String>,
    pub provider_network_id: Option<String>,
    pub type_id: Option<String>,
    pub provider_account_id: Option<String>,
    pub tenant_id: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct VirtualCircuitPayload {
    pub cid: String,
    pub status: String,
    pub provider_network_id: String,
    pub type_id: String,
    pub provider_account_id: Option<String>,
    pub tenant_id: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

/// Hydrated virtual circuit list item — includes provider-network, type, provider
/// account and tenant names for the collection list endpoint. The collection row
/// has no owner, tags or custom fields.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct VirtualCircuitListItemResponse {
    pub id: Uuid,
    pub cid: String,
    pub status: String,
    pub provider_network_id: Uuid,
    pub provider_network_name: Option<String>,
    pub type_id: Uuid,
    pub type_name: Option<String>,
    pub provider_account_id: Option<Uuid>,
    pub provider_account_name: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub tenant_name: Option<String>,
    pub description: String,
    pub comments: String,
}

fn map_virtual_circuit_list_item(item: VirtualCircuitListItem) -> VirtualCircuitListItemResponse {
    let VirtualCircuitListItem {
        record,
        provider_network_name,
        type_name,
        provider_account_name,
        tenant_name,
    } = item;
    VirtualCircuitListItemResponse {
        id: record.id,
        cid: record.cid,
        status: record.status,
        provider_network_id: record.provider_network_id,
        provider_network_name,
        type_id: record.type_id,
        type_name,
        provider_account_id: record.provider_account_id,
        provider_account_name,
        tenant_id: record.tenant_id,
        tenant_name,
        description: record.description,
        comments: record.comments,
    }
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `circuits.virtualcircuit`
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

/// The typed Inventory row scope of one virtual-circuit read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
async fn virtual_circuit_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(VIRTUAL_CIRCUIT_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(
        state,
        context,
        VIRTUAL_CIRCUIT_CONTENT_TYPE,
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

/// The label scopes of one virtual-circuit collection read. Every reference
/// class is decided on its own through the canonical association helper, so a
/// grant for virtual circuits never renders a reference name the caller cannot
/// read. No grant for a class stays the constant `Never` (label withheld).
#[derive(Default)]
struct VirtualCircuitLabelScopes {
    provider_network: Option<VisibilityPredicate>,
    virtual_circuit_type: Option<VisibilityPredicate>,
    provider_account: Option<VisibilityPredicate>,
    tenant: Option<VisibilityPredicate>,
}

impl VirtualCircuitLabelScopes {
    fn borrow(&self) -> VirtualCircuitLabelVisibility<'_> {
        VirtualCircuitLabelVisibility {
            provider_network: self.provider_network.as_ref(),
            virtual_circuit_type: self.virtual_circuit_type.as_ref(),
            provider_account: self.provider_account.as_ref(),
            tenant: self.tenant.as_ref(),
        }
    }
}

async fn virtual_circuit_label_scopes(
    state: &AppState,
    context: &RequestContext,
) -> Result<VirtualCircuitLabelScopes, AppError> {
    let policy_context: InventoryReadPolicyContext =
        resolve_inventory_read_context(state, context).await?;
    let mut host_visibility = HostVisibility::default();
    let provider_network = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        VIRTUAL_CIRCUIT_PROVIDER_NETWORK_CONTENT_TYPE,
    )
    .await?;
    let virtual_circuit_type = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        VIRTUAL_CIRCUIT_TYPE_CONTENT_TYPE,
    )
    .await?;
    let provider_account = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        VIRTUAL_CIRCUIT_PROVIDER_ACCOUNT_CONTENT_TYPE,
    )
    .await?;
    let tenant = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        VIRTUAL_CIRCUIT_TENANT_CONTENT_TYPE,
    )
    .await?;
    Ok(VirtualCircuitLabelScopes {
        provider_network: (!provider_network.is_always()).then_some(provider_network),
        virtual_circuit_type: (!virtual_circuit_type.is_always()).then_some(virtual_circuit_type),
        provider_account: (!provider_account.is_always()).then_some(provider_account),
        tenant: (!tenant.is_always()).then_some(tenant),
    })
}

/// The payload-owned columns of one request. `cid`, `status`,
/// `provider_network_id` and `type_id` are required; the optional references keep
/// their omission as `NULL`; `description` and `comments` are `NOT NULL` without a
/// schema default, so an omitted or explicit-`null` value is stored as the empty
/// string exactly as the DTO spells it.
fn virtual_circuit_write(
    id: Uuid,
    payload: &VirtualCircuitPayload,
) -> Result<VirtualCircuitWrite, AppError> {
    Ok(VirtualCircuitWrite {
        id,
        cid: parse_required_string(&payload.cid, "cid")?,
        status: parse_required_string(&payload.status, "status")?,
        provider_network_id: parse_uuid(&payload.provider_network_id, "provider_network_id")?,
        type_id: parse_uuid(&payload.type_id, "type_id")?,
        provider_account_id: parse_optional_uuid(
            payload.provider_account_id.clone(),
            "provider_account_id",
        )?,
        tenant_id: parse_optional_uuid(payload.tenant_id.clone(), "tenant_id")?,
        description: payload.description.clone().unwrap_or_default(),
        comments: payload.comments.clone().unwrap_or_default(),
    })
}

/// List virtual circuits.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/virtual-circuits",
    operation_id = "list_inventory_virtual_circuits",
    tag = "inventory",
    params(VirtualCircuitListQuery),
    responses(
        (status = 200, description = "Virtual circuits", body = InventoryListEnvelope<VirtualCircuitListItemResponse>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_virtual_circuits(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<VirtualCircuitListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match virtual_circuit_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let labels = match virtual_circuit_label_scopes(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut filter = VirtualCircuitListParams {
        limit: query.limit,
        offset: query.offset,
        status: parse_csv_strings(query.status.as_deref()),
        provider_network_ids: Vec::new(),
        type_ids: Vec::new(),
        provider_account_ids: Vec::new(),
        tenant_ids: Vec::new(),
        search: piping_inventory_domain::shared::list_query::search_pattern(
            query.search.as_deref(),
        ),
        sort: None,
        visibility: visibility.as_ref(),
        labels: labels.borrow(),
    };
    filter.provider_network_ids =
        match parse_csv_uuids(query.provider_network_id.as_deref(), "provider_network_id") {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    filter.type_ids = match parse_csv_uuids(query.type_id.as_deref(), "type_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    filter.provider_account_ids =
        match parse_csv_uuids(query.provider_account_id.as_deref(), "provider_account_id") {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    filter.tenant_ids = match parse_csv_uuids(query.tenant_id.as_deref(), "tenant_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    filter.sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        VIRTUAL_CIRCUIT_COLUMNS,
    ) {
        Ok(sort) => sort,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    match state
        .repositories
        .virtual_circuits
        .list_hydrated(filter)
        .await
    {
        Ok((records, total)) => {
            let items: Vec<VirtualCircuitListItemResponse> = records
                .into_iter()
                .map(map_virtual_circuit_list_item)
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

/// Get a virtual circuit.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/virtual-circuits/{id}",
    operation_id = "get_inventory_virtual_circuit",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Virtual circuit ID"),
    ),
    responses(
        (status = 200, description = "Virtual circuit", body = VirtualCircuit),
        (status = 404, description = "Virtual circuit not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_virtual_circuit(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match virtual_circuit_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let entity_id = match parse_uuid(&id, "virtual_circuit_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .virtual_circuits
        .get_by_id(entity_id, visibility.as_ref())
        .await
    {
        Ok(Some(item)) => masked_inventory_response(&state, StatusCode::OK, item).await,
        Ok(None) => handle_app_error(AppError::NotFound("Virtual circuit not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a virtual circuit.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/virtual-circuits",
    operation_id = "create_inventory_virtual_circuit",
    tag = "inventory",
    request_body = VirtualCircuitPayload,
    responses(
        (status = 201, description = "Virtual circuit created", body = VirtualCircuit),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_virtual_circuit(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<VirtualCircuitPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let new_circuit = match virtual_circuit_write(Uuid::now_v7(), &payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .virtual_circuits
        .create(&new_circuit, &mut access)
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

/// Bulk-create virtual circuits.
///
/// The batch is not atomic: every item runs the canonical writer in its own
/// transaction with its own authority decision and reference checks, so an
/// authorized sibling keeps its row while a denied, conflicting or invalid item
/// reports its own indexed outcome.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/virtual-circuits/bulk",
    operation_id = "bulk_create_inventory_virtual_circuits",
    tag = "inventory",
    request_body = BulkCreateRequest<VirtualCircuitPayload>,
    responses(
        (status = 200, description = "Bulk virtual circuit create result", body = BulkCreateResponse<VirtualCircuit>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_virtual_circuits(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<VirtualCircuitPayload>>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };

    let mut created = Vec::new();
    let mut errors = Vec::new();

    for (index, payload) in items.into_iter().enumerate() {
        let new_circuit = match virtual_circuit_write(Uuid::now_v7(), &payload) {
            Ok(value) => value,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        let mut access = MutationAccess::new(&state, &request_context);
        match state
            .repositories
            .virtual_circuits
            .create(&new_circuit, &mut access)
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
        tracing::error!(%error, "Virtual circuit bulk projection failed after writes");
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

/// Update a virtual circuit.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/virtual-circuits/{id}",
    operation_id = "update_inventory_virtual_circuit",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Virtual circuit ID"),
    ),
    request_body = VirtualCircuitPayload,
    responses(
        (status = 200, description = "Virtual circuit updated", body = VirtualCircuit),
        (status = 404, description = "Virtual circuit not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_virtual_circuit(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<VirtualCircuitPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let entity_id = match parse_uuid(&id, "virtual_circuit_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let circuit = match virtual_circuit_write(entity_id, &payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .virtual_circuits
        .update(&circuit, &mut access)
        .await
    {
        Ok(Some(item)) => {
            // The canonical writer committed the payload inside its own
            // transaction; invalidate on that fact before the projection, so a
            // projection failure cannot leave the committed update uninvalidated.
            bump_host_config_cache_generation(&state).await;
            masked_inventory_response(&state, StatusCode::OK, item).await
        }
        Ok(None) => handle_app_error(AppError::NotFound("Virtual circuit not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a virtual circuit.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/virtual-circuits/{id}",
    operation_id = "delete_inventory_virtual_circuit",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Virtual circuit ID"),
    ),
    responses(
        (status = 204, description = "Virtual circuit deleted"),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_virtual_circuit(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let entity_id = match parse_uuid(&id, "virtual_circuit_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .virtual_circuits
        .delete(entity_id, &mut access)
        .await
    {
        // The existing contract is kept: an authorized delete of an absent row
        // stays 404, and Delete authority is decided on the requested identity
        // before any lookup, so an unauthorized caller sees the same refusal for
        // a present and a missing id.
        Ok(0) => handle_app_error(AppError::NotFound("Virtual circuit not found".to_string())),
        Ok(_) => {
            bump_host_config_cache_generation(&state).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}
