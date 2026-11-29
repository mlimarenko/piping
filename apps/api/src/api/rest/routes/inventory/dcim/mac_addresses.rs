//! MAC addresses REST routes — typed read scope, the polymorphic assignment label
//! and the transaction-bound mutation port.
//!
//! `dcim.macaddress` is a registered coarse public type: its row predicate is the
//! identity and the `object_type` discriminator only. `assigned_object` is a
//! polymorphic generic FK with no database constraint, so a page resolves the
//! stored `(assigned_object_type_id, assigned_object_id)` pair through the
//! caller's per-type predicate: an unreadable target keeps its stored token and
//! loses only the label. `custom_fields` is projected through the canonical
//! masked owner, never as the raw stored document.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use uuid::Uuid;

use serde::{Deserialize, Serialize};

use crate::api::connection_target_visibility::{
    InventoryReadVisibility, resolve_inventory_read_context,
};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::inventory::domain::content_type::MAC_ASSIGNED_OBJECT_TYPES;
use piping_inventory_domain::inventory::domain::{MacAddress, ObjectRef, content_type};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::mac_address_repository::MacAddressRecord;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    MAC_ADDRESS_COLUMNS, MacAddressFilter, MacAddressRepository,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_uuids};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::association_access::resolve_association_refs;
use super::super::{
    BulkCreateRequest, BulkCreateResponse, InventoryListEnvelope, ObjectRefInput,
    bump_host_config_cache_generation, parse_required_string, parse_uuid, push_bulk_error,
    require_bulk_items, resolve_object_type,
};

const MAC_ADDRESS_CONTENT_TYPE: &str = "dcim.macaddress";

#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct MacAddressListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    /// Comma-separated assigned object content-type ids; matches any (`IN`).
    pub assigned_object_type_id: Option<String>,
    /// Comma-separated assigned object ids; matches any (`IN`).
    pub assigned_object_id: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MacAddressPayload {
    pub mac_address: String,
    /// Canonical polymorphic assignment: `{ object_type: "app_label.model",
    /// object_id }`. `null`/absent clears the assignment. Allowed targets:
    /// `dcim.interface`, `virtualization.vminterface`.
    pub assigned_object: Option<ObjectRefInput>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

/// Response projection for a MAC address.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct MacAddressResponse {
    pub id: Uuid,
    pub mac_address: String,
    /// Materialized polymorphic assignment, or `null` when unassigned.
    pub assigned_object: Option<ObjectRef>,
    pub description: String,
    pub comments: String,
    pub custom_fields: Option<serde_json::Value>,
}

super::super::impl_inventory_custom_fields!(MacAddressResponse, "dcim.macaddress");

fn map_mac_address(record: MacAddressRecord) -> MacAddressResponse {
    MacAddressResponse {
        id: record.id,
        mac_address: record.mac_address,
        assigned_object: record.assigned_object,
        description: record.description,
        comments: record.comments,
        custom_fields: None,
    }
}

fn read_predicate(decision: InventoryReadVisibility) -> Result<VisibilityPredicate, AppError> {
    match decision {
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
    }
}

/// The typed Inventory row scope of one MAC address read. The class is coarse, so
/// only the identity and the `dcim.macaddress` discriminator are representable.
fn mac_address_read_predicate(
    policy_context: &crate::api::connection_target_visibility::InventoryReadPolicyContext,
) -> Result<VisibilityPredicate, AppError> {
    // Derive facets from the registry; never invent keys.
    let facets: Vec<Facet> = content_type::inventory_type_attribute_keys(MAC_ADDRESS_CONTENT_TYPE)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect();
    read_predicate(policy_context.compile(MAC_ADDRESS_CONTENT_TYPE, &facets)?)
}

/// Resolve the stored assignment pairs of one page through the caller's per-type
/// predicate. A hidden or missing target keeps its stored identity and token and
/// loses only the label; only an unknown content-type id falls back to the
/// canonical empty `object_type`.
async fn apply_assigned_object_refs(
    state: &AppState,
    context: &RequestContext,
    records: &mut [MacAddressRecord],
) -> Result<(), AppError> {
    let pairs: Vec<(Uuid, Uuid)> = records
        .iter()
        .filter_map(|record| {
            record
                .assigned_object_type_id
                .zip(record.assigned_object_id)
        })
        .collect();
    let refs = resolve_association_refs(state, context, &pairs).await?;
    for record in records {
        let Some((type_id, object_id)) = record
            .assigned_object_type_id
            .zip(record.assigned_object_id)
        else {
            continue;
        };
        record.assigned_object = Some(refs.get(&(type_id, object_id)).cloned().unwrap_or(
            ObjectRef {
                object_type: String::new(),
                object_id,
                label: None,
            },
        ));
    }
    Ok(())
}

struct ParsedMacAddress {
    mac_address: String,
    assigned_object_type_id: Option<Uuid>,
    assigned_object_id: Option<Uuid>,
}

/// Validate + resolve the MAC payload, including its optional polymorphic
/// assignment (token → seeded content-type id, gated by the allowed subset).
async fn parse_mac_address_payload(
    state: &AppState,
    payload: &MacAddressPayload,
) -> Result<ParsedMacAddress, AppError> {
    let (assigned_object_type_id, assigned_object_id) = match &payload.assigned_object {
        Some(input) => {
            let type_id = resolve_object_type(
                &state.db_pool,
                &input.object_type,
                MAC_ASSIGNED_OBJECT_TYPES,
            )
            .await?;
            (Some(type_id), Some(input.object_id))
        }
        None => (None, None),
    };
    Ok(ParsedMacAddress {
        mac_address: parse_required_string(&payload.mac_address, "mac_address")?,
        assigned_object_type_id,
        assigned_object_id,
    })
}

fn build_mac_address(id: Uuid, parsed: ParsedMacAddress, payload: MacAddressPayload) -> MacAddress {
    MacAddress {
        id,
        mac_address: parsed.mac_address,
        assigned_object_type_id: parsed.assigned_object_type_id,
        assigned_object_id: parsed.assigned_object_id,
        description: payload.description.unwrap_or_default(),
        comments: payload.comments.unwrap_or_default(),
        ..Default::default()
    }
}

/// List MAC addresses.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/mac-addresses",
    operation_id = "list_inventory_mac_addresses",
    tag = "inventory",
    params(MacAddressListQuery),
    responses(
        (status = 200, description = "MAC addresses; requires read access to dcim.macaddress rows. The assigned_object label is rendered only when the target is readable", body = InventoryListEnvelope<MacAddressResponse>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory read denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_mac_addresses(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<MacAddressListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let read_context = match resolve_inventory_read_context(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match mac_address_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        MAC_ADDRESS_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let assigned_object_type_id = match parse_csv_uuids(
        query.assigned_object_type_id.as_deref(),
        "assigned_object_type_id",
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let assigned_object_id =
        match parse_csv_uuids(query.assigned_object_id.as_deref(), "assigned_object_id") {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    let filter = MacAddressFilter {
        search: piping_inventory_domain::shared::list_query::search_pattern(
            query.search.as_deref(),
        ),
        assigned_object_type_id,
        assigned_object_id,
        sort,
        visibility: (!visibility.is_always()).then_some(visibility),
    };
    match state
        .repositories
        .mac_addresses
        .list_paginated(query.limit, query.offset, filter)
        .await
    {
        Ok((mut records, total)) => {
            if let Err(error) =
                apply_assigned_object_refs(&state, &request_context, &mut records).await
            {
                return handle_app_error(error);
            }
            let mut items: Vec<MacAddressResponse> =
                records.into_iter().map(map_mac_address).collect();
            if let Err(error) =
                super::super::mask_inventory_projection_page(&state, &mut items).await
            {
                return handle_app_error(error);
            }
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

/// Get a MAC address.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/mac-addresses/{id}",
    operation_id = "get_inventory_mac_address",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "MAC address ID"),
    ),
    responses(
        (status = 200, description = "MAC address", body = MacAddressResponse),
        (status = 403, description = "Inventory read denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "MAC address not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_mac_address(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let read_context = match resolve_inventory_read_context(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match mac_address_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let entity_id = match parse_uuid(&id, "mac_address_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .mac_addresses
        .get_visible_by_id(entity_id, &visibility)
        .await
    {
        Ok(Some(record)) => {
            let mut records = [record];
            if let Err(error) =
                apply_assigned_object_refs(&state, &request_context, &mut records).await
            {
                return handle_app_error(error);
            }
            let [record] = records;
            super::super::masked_inventory_response(&state, StatusCode::OK, map_mac_address(record))
                .await
        }
        Ok(None) => handle_app_error(AppError::NotFound("MAC address not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a MAC address.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/mac-addresses",
    operation_id = "create_inventory_mac_address",
    tag = "inventory",
    request_body = MacAddressPayload,
    responses(
        (status = 201, description = "MAC address created", body = MacAddressResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory write denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_mac_address(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<MacAddressPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let parsed = match parse_mac_address_payload(&state, &payload).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let item = build_mac_address(Uuid::now_v7(), parsed, payload);
    match state
        .repositories
        .mac_addresses
        .create(&item, &mut MutationAccess::new(&state, &request_context))
        .await
    {
        Ok(record) => {
            bump_host_config_cache_generation(&state).await;
            super::super::masked_inventory_response(
                &state,
                StatusCode::CREATED,
                map_mac_address(record),
            )
            .await
        }
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create MAC addresses.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/mac-addresses/bulk",
    operation_id = "bulk_create_inventory_mac_addresses",
    tag = "inventory",
    request_body = BulkCreateRequest<MacAddressPayload>,
    responses(
        (status = 200, description = "Bulk MAC address create result", body = BulkCreateResponse<MacAddressResponse>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_mac_addresses(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<MacAddressPayload>>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };

    let mut created = Vec::new();
    let mut errors = Vec::new();
    let mut authorize = MutationAccess::new(&state, &request_context);

    for (index, payload) in items.into_iter().enumerate() {
        let parsed = match parse_mac_address_payload(&state, &payload).await {
            Ok(value) => value,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        let item = build_mac_address(Uuid::now_v7(), parsed, payload);
        // One item, one owning transaction: its candidate decisions are replayed
        // immediately before its own commit, and a refusal rolls that item back
        // alone so the batch keeps its partial-success contract.
        match state
            .repositories
            .mac_addresses
            .create(&item, &mut authorize)
            .await
        {
            Ok(record) => created.push(map_mac_address(record)),
            Err(error) => push_bulk_error(&mut errors, index, error),
        }
    }

    if !created.is_empty() {
        bump_host_config_cache_generation(&state).await;
    }

    if let Err(error) = super::super::mask_inventory_projection_page(&state, &mut created).await {
        return handle_app_error(error);
    }

    (StatusCode::OK, Json(BulkCreateResponse { created, errors })).into_response()
}

/// Update a MAC address.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/mac-addresses/{id}",
    operation_id = "update_inventory_mac_address",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "MAC address ID"),
    ),
    request_body = MacAddressPayload,
    responses(
        (status = 200, description = "MAC address updated", body = MacAddressResponse),
        (status = 403, description = "Inventory write denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "MAC address not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_mac_address(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<MacAddressPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let entity_id = match parse_uuid(&id, "mac_address_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let parsed = match parse_mac_address_payload(&state, &payload).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let item = build_mac_address(entity_id, parsed, payload);
    match state
        .repositories
        .mac_addresses
        .update(&item, &mut MutationAccess::new(&state, &request_context))
        .await
    {
        Ok(Some(record)) => {
            bump_host_config_cache_generation(&state).await;
            super::super::masked_inventory_response(&state, StatusCode::OK, map_mac_address(record))
                .await
        }
        Ok(None) => handle_app_error(AppError::NotFound("MAC address not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a MAC address.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/mac-addresses/{id}",
    operation_id = "delete_inventory_mac_address",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "MAC address ID"),
    ),
    responses(
        (status = 204, description = "MAC address deleted"),
        (status = 403, description = "Inventory write denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_mac_address(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let entity_id = match parse_uuid(&id, "mac_address_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .mac_addresses
        .delete(
            entity_id,
            &mut MutationAccess::new(&state, &request_context),
        )
        .await
    {
        Ok(true) => {
            bump_host_config_cache_generation(&state).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => handle_app_error(AppError::NotFound("MAC address not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}
