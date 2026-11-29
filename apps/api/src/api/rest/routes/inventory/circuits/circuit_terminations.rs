//! Circuit termination REST routes — list, detail, create, update, delete, bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `CircuitTerminationRepository` on `AppState`. Reads are scoped by the caller's
//! typed Inventory row predicate, and every mutation is decided by the canonical
//! `InventoryMutationAuthorizer` inside the repository's own transaction. The
//! route keeps no separate coarse Inventory preflight, so the object decision and
//! the required parent it attaches are one write unit.
//!
//! `circuits.circuittermination` is a registered coarse public type: a
//! resource-level `Read × Inventory` grant admits the collection, an object-scoped
//! deny hides its row from the page, the total and the detail alike, and a request
//! with no applicable read grant is refused before any row is touched.
//!
//! The payload owns `term_side`, `circuit_id`, `xconnect_id`, `pp_info`,
//! `port_speed`, `upstream_speed`, `mark_connected` and `description` only. The
//! response is the stored row; its `custom_fields` value is the canonical
//! caller-scoped masked view of the stored document, never the raw JSONB and never
//! a second CF vocabulary invented here. `PUT` keeps its full-replace contract:
//! all eight payload columns are written and an omitted JSON field resolves to the
//! same default this endpoint already stored.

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
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::CircuitTermination;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    CIRCUIT_TERMINATION_COLUMNS, CIRCUIT_TERMINATION_CONTENT_TYPE, CircuitTerminationListParams,
    CircuitTerminationRepository, NewCircuitTermination, SortSpec, UpdateCircuitTermination,
    parse_csv_strings, parse_csv_uuids, validate_circuit_termination_target,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;

use super::super::{
    BulkCreateRequest, BulkCreateResponse, InventoryListEnvelope,
    bump_host_config_cache_generation, masked_custom_fields, masked_custom_fields_page,
    parse_required_string, parse_uuid, push_bulk_error, require_bulk_items,
};

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct CircuitTerminationListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub term_side: Option<String>,
    pub circuit_id: Option<String>,
    pub mark_connected: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct CircuitTerminationPayload {
    pub term_side: String,
    pub circuit_id: String,
    pub termination_type: Option<String>,
    pub termination_id: Option<String>,
    pub xconnect_id: Option<String>,
    pub pp_info: Option<String>,
    pub port_speed: Option<i32>,
    pub upstream_speed: Option<i32>,
    pub mark_connected: Option<bool>,
    pub description: Option<String>,
}

struct ParsedCircuitTermination {
    term_side: String,
    circuit_id: Uuid,
    termination_type: Option<String>,
    termination_id: Option<Uuid>,
}

fn parse_circuit_termination_payload(
    payload: &CircuitTerminationPayload,
) -> Result<ParsedCircuitTermination, AppError> {
    let term_side = parse_required_string(&payload.term_side, "term_side")?;
    let circuit_id = parse_uuid(&payload.circuit_id, "circuit_id")?;
    let raw_type = payload
        .termination_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_id = payload
        .termination_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let parsed_termination_id = match raw_id {
        Some(value) => Some(parse_uuid(value, "termination_id")?),
        None => None,
    };
    let validated = validate_circuit_termination_target(&term_side, raw_type, parsed_termination_id)?;
    let (termination_type, termination_id) = match validated {
        Some((token, id)) => (Some(token.to_string()), Some(id)),
        None => (None, None),
    };
    Ok(ParsedCircuitTermination {
        term_side,
        circuit_id,
        termination_type,
        termination_id,
    })
}

fn new_termination(
    id: Uuid,
    parsed: ParsedCircuitTermination,
    payload: CircuitTerminationPayload,
) -> NewCircuitTermination {
    NewCircuitTermination {
        id,
        term_side: parsed.term_side,
        circuit_id: parsed.circuit_id,
        termination_type: parsed.termination_type,
        termination_id: parsed.termination_id,
        xconnect_id: payload.xconnect_id.unwrap_or_default(),
        pp_info: payload.pp_info.unwrap_or_default(),
        port_speed: payload.port_speed,
        upstream_speed: payload.upstream_speed,
        mark_connected: payload.mark_connected.unwrap_or_default(),
        description: payload.description.unwrap_or_default(),
    }
}

fn termination_changes(
    parsed: ParsedCircuitTermination,
    payload: CircuitTerminationPayload,
) -> UpdateCircuitTermination {
    UpdateCircuitTermination {
        term_side: parsed.term_side,
        circuit_id: parsed.circuit_id,
        termination_type: parsed.termination_type,
        termination_id: parsed.termination_id,
        xconnect_id: payload.xconnect_id.unwrap_or_default(),
        pp_info: payload.pp_info.unwrap_or_default(),
        port_speed: payload.port_speed,
        upstream_speed: payload.upstream_speed,
        mark_connected: payload.mark_connected.unwrap_or_default(),
        description: payload.description.unwrap_or_default(),
    }
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `circuits.circuittermination`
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

/// The typed Inventory row scope of one termination read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
async fn circuit_termination_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(CIRCUIT_TERMINATION_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(
        state,
        context,
        CIRCUIT_TERMINATION_CONTENT_TYPE,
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

/// The single-row response value with its canonical masked custom-field view.
async fn mask_termination(
    state: &AppState,
    mut item: CircuitTermination,
) -> Result<CircuitTermination, AppError> {
    let raw = item
        .custom_fields
        .clone()
        .unwrap_or(serde_json::Value::Null);
    item.custom_fields =
        Some(masked_custom_fields(state, CIRCUIT_TERMINATION_CONTENT_TYPE, item.id, &raw).await?);
    Ok(item)
}

/// One batched masking pass for a whole page: secrets are never returned raw,
/// the stored column stays untouched, and the list pays one pass, not one per row.
async fn mask_termination_page(
    state: &AppState,
    items: &mut [CircuitTermination],
) -> Result<(), AppError> {
    let cf_entities: Vec<(Uuid, serde_json::Value)> = items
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
    let masked =
        masked_custom_fields_page(state, CIRCUIT_TERMINATION_CONTENT_TYPE, cf_entities).await?;
    for (item, view) in items.iter_mut().zip(masked) {
        item.custom_fields = Some(view);
    }
    Ok(())
}

/// List circuit terminations.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/circuit-terminations",
    operation_id = "list_inventory_circuit_terminations",
    tag = "inventory",
    params(CircuitTerminationListQuery),
    responses(
        (status = 200, description = "Circuit terminations", body = InventoryListEnvelope<CircuitTermination>),
        (status = "4XX", description = "Circuit termination list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit termination list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_circuit_terminations(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<CircuitTerminationListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match circuit_termination_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        CIRCUIT_TERMINATION_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let circuit_ids = match parse_csv_uuids(query.circuit_id.as_deref(), "circuit_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let params = CircuitTerminationListParams {
        limit: query.limit,
        offset: query.offset,
        term_side: parse_csv_strings(query.term_side.as_deref()),
        circuit_id: circuit_ids,
        mark_connected: parse_csv_strings(query.mark_connected.as_deref()),
        search: piping_inventory_domain::shared::list_query::search_pattern(
            query.search.as_deref(),
        ),
        sort,
        visibility: visibility.as_ref(),
    };
    match state
        .repositories
        .circuit_terminations
        .list_page(params)
        .await
    {
        Ok((mut items, total)) => {
            if let Err(error) = mask_termination_page(&state, &mut items).await {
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

/// Get a circuit termination.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/circuit-terminations/{id}",
    operation_id = "get_inventory_circuit_termination",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Circuit termination ID"),
    ),
    responses(
        (status = 200, description = "Circuit termination", body = CircuitTermination),
        (status = 404, description = "Circuit termination not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Circuit termination get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit termination get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_circuit_termination(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match circuit_termination_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let entity_id = match parse_uuid(&id, "circuit_termination_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .circuit_terminations
        .get_by_id(entity_id, visibility.as_ref())
        .await
    {
        Ok(Some(item)) => match mask_termination(&state, item).await {
            Ok(item) => (StatusCode::OK, Json(item)).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound(
            "Circuit termination not found".to_string(),
        )),
        Err(error) => handle_app_error(error),
    }
}

/// Create a circuit termination.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/circuit-terminations",
    operation_id = "create_inventory_circuit_termination",
    tag = "inventory",
    request_body = CircuitTerminationPayload,
    responses(
        (status = 201, description = "Circuit termination created", body = CircuitTermination),
        (status = "4XX", description = "Circuit termination create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit termination create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_circuit_termination(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CircuitTerminationPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let parsed = match parse_circuit_termination_payload(&payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let new_item = new_termination(Uuid::now_v7(), parsed, payload);

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .circuit_terminations
        .create(&new_item, &mut access)
        .await
    {
        Ok(stored) => {
            bump_host_config_cache_generation(&state).await;
            match mask_termination(&state, stored).await {
                Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
                Err(error) => handle_app_error(error),
            }
        }
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create circuit terminations.
///
/// The batch keeps its existing per-item contract: each row is created by the
/// same transactional writer, a rejected row is reported at its one-based index,
/// the accepted siblings persist, and the response is `200` with both lists.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/circuit-terminations/bulk",
    operation_id = "bulk_create_inventory_circuit_terminations",
    tag = "inventory",
    request_body = BulkCreateRequest<CircuitTerminationPayload>,
    responses(
        (status = 200, description = "Bulk circuit termination create result", body = BulkCreateResponse<CircuitTermination>),
        (status = "4XX", description = "Bulk circuit termination create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk circuit termination create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_circuit_terminations(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<CircuitTerminationPayload>>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };

    let mut created = Vec::new();
    let mut errors = Vec::new();

    for (index, payload) in items.into_iter().enumerate() {
        let parsed = match parse_circuit_termination_payload(&payload) {
            Ok(value) => value,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        let new_item = new_termination(Uuid::now_v7(), parsed, payload);
        let mut access = MutationAccess::new(&state, &request_context);
        match state
            .repositories
            .circuit_terminations
            .create(&new_item, &mut access)
            .await
        {
            Ok(stored) => created.push(stored),
            Err(error) => push_bulk_error(&mut errors, index, error),
        }
    }

    if !created.is_empty() {
        bump_host_config_cache_generation(&state).await;
        // The same batched canonical mask as the list: one pass, no per-item
        // masking and no raw persisted value in the response.
        if let Err(error) = mask_termination_page(&state, &mut created).await {
            return handle_app_error(error);
        }
    }

    (StatusCode::OK, Json(BulkCreateResponse { created, errors })).into_response()
}

/// Update a circuit termination.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/circuit-terminations/{id}",
    operation_id = "update_inventory_circuit_termination",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Circuit termination ID"),
    ),
    request_body = CircuitTerminationPayload,
    responses(
        (status = 200, description = "Circuit termination updated", body = CircuitTermination),
        (status = 404, description = "Circuit termination not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Circuit termination update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit termination update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_circuit_termination(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<CircuitTerminationPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let entity_id = match parse_uuid(&id, "circuit_termination_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let parsed = match parse_circuit_termination_payload(&payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let changes = termination_changes(parsed, payload);

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .circuit_terminations
        .update(entity_id, &changes, &mut access)
        .await
    {
        Ok(Some(stored)) => {
            bump_host_config_cache_generation(&state).await;
            match mask_termination(&state, stored).await {
                Ok(item) => (StatusCode::OK, Json(item)).into_response(),
                Err(error) => handle_app_error(error),
            }
        }
        Ok(None) => handle_app_error(AppError::NotFound(
            "Circuit termination not found".to_string(),
        )),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a circuit termination.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/circuit-terminations/{id}",
    operation_id = "delete_inventory_circuit_termination",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Circuit termination ID"),
    ),
    responses(
        (status = 204, description = "Circuit termination deleted"),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Circuit termination delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit termination delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_circuit_termination(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let entity_id = match parse_uuid(&id, "circuit_termination_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    // The canonical writer decides `Delete` on this requested identity inside its
    // transaction; the route keeps no separate authority preflight. An authorized
    // request for an absent row keeps this endpoint's existing `404`.
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .circuit_terminations
        .delete(entity_id, &mut access)
        .await
    {
        Ok(()) => {
            bump_host_config_cache_generation(&state).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => handle_app_error(
            crate::api::rest::request_context::project_inventory_delete_error(
                &state,
                &request_context,
                error,
            )
            .await,
        ),
    }
}
