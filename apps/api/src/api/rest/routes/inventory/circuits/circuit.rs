//! Circuits REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `CircuitRepository` on `AppState`. Reads are scoped by the caller's typed
//! Inventory row predicate, each hydrated reference label (`provider_name`,
//! `type_name`, `tenant_name`) is scoped by the referenced class's own predicate,
//! and every mutation is decided by the canonical `InventoryMutationAuthorizer`
//! inside the repository's own transaction. The route keeps no separate coarse
//! Inventory preflight, so the object decision and the references it attaches are
//! one write unit.
//!
//! The payload owns `cid`, `status`, `provider_id`, `type_id`, `tenant_id`,
//! `provider_account_id`, `termination_a_id`, `termination_z_id`, `install_date`,
//! `termination_date`, `commit_rate`, `description`, `comments`, `distance` and
//! `distance_unit` only. `owner_id`, `tags`, the custom-field document and the
//! import watermark are not in the request body, and neither response exposes a
//! custom-field column: the collection row and the detail DTO are the stored
//! scalar row. `provider_account_id` stays a structural id with no label.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use chrono::NaiveDate;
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
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::association_access::{
    HostVisibility, resolve_inventory_type_read_predicate,
};
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    BulkCircuitResult, CIRCUIT_COLUMNS, CIRCUIT_CONTENT_TYPE, CIRCUIT_TENANT_CONTENT_TYPE,
    CIRCUIT_TYPE_CONTENT_TYPE, CircuitLabelVisibility, CircuitListItem, CircuitListParams,
    CircuitRecord, CircuitRepository, NewCircuit, PROVIDER_CONTENT_TYPE, SortSpec, UpdateCircuit,
    parse_csv_strings, parse_csv_uuids,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;

use super::super::{InventoryListEnvelope, parse_optional_uuid, parse_required_string, parse_uuid};

/// Query parameters for circuit listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct CircuitListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub provider_id: Option<String>,
    pub tenant_id: Option<String>,
    pub type_id: Option<String>,
    pub status: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CircuitCreatePayload {
    pub cid: String,
    pub status: Option<String>,
    pub provider_id: String,
    pub type_id: String,
    pub tenant_id: Option<String>,
    pub provider_account_id: Option<String>,
    pub termination_a_id: Option<String>,
    pub termination_z_id: Option<String>,
    pub install_date: Option<NaiveDate>,
    pub termination_date: Option<NaiveDate>,
    pub commit_rate: Option<i32>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub distance: Option<f64>,
    pub distance_unit: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CircuitUpdatePayload {
    pub cid: Option<String>,
    pub status: Option<String>,
    pub provider_id: Option<String>,
    pub type_id: Option<String>,
    pub tenant_id: Option<String>,
    pub provider_account_id: Option<String>,
    pub termination_a_id: Option<String>,
    pub termination_z_id: Option<String>,
    pub install_date: Option<NaiveDate>,
    pub termination_date: Option<NaiveDate>,
    pub commit_rate: Option<i32>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub distance: Option<f64>,
    pub distance_unit: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CircuitBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<CircuitCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CircuitResponse {
    pub id: Uuid,
    pub cid: String,
    pub status: String,
    pub provider_id: Uuid,
    pub type_id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub provider_account_id: Option<Uuid>,
    pub termination_a_id: Option<Uuid>,
    pub termination_z_id: Option<Uuid>,
    pub install_date: Option<NaiveDate>,
    pub termination_date: Option<NaiveDate>,
    pub commit_rate: Option<i32>,
    pub description: String,
    pub comments: String,
    pub distance: Option<f64>,
    pub distance_unit: Option<String>,
}

/// Hydrated circuit list item — extends `CircuitResponse` with FK names.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CircuitListItemResponse {
    pub id: Uuid,
    pub cid: String,
    pub status: String,
    pub provider_id: Uuid,
    pub provider_name: Option<String>,
    pub type_id: Uuid,
    pub type_name: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub tenant_name: Option<String>,
    pub provider_account_id: Option<Uuid>,
    pub termination_a_id: Option<Uuid>,
    pub termination_z_id: Option<Uuid>,
    pub install_date: Option<NaiveDate>,
    pub termination_date: Option<NaiveDate>,
    pub commit_rate: Option<i32>,
    pub description: String,
    pub comments: String,
    pub distance: Option<f64>,
    pub distance_unit: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkCircuitResponse {
    pub created: Vec<CircuitResponse>,
    pub errors: Vec<String>,
}

fn map_circuit_list_item(item: CircuitListItem) -> CircuitListItemResponse {
    let CircuitListItem {
        record,
        provider_name,
        type_name,
        tenant_name,
    } = item;
    CircuitListItemResponse {
        id: record.id,
        cid: record.cid,
        status: record.status,
        provider_id: record.provider_id,
        provider_name,
        type_id: record.type_id,
        type_name,
        tenant_id: record.tenant_id,
        tenant_name,
        provider_account_id: record.provider_account_id,
        termination_a_id: record.termination_a_id,
        termination_z_id: record.termination_z_id,
        install_date: record.install_date,
        termination_date: record.termination_date,
        commit_rate: record.commit_rate,
        description: record.description,
        comments: record.comments,
        distance: record.distance,
        distance_unit: record.distance_unit,
    }
}

fn map_circuit(record: CircuitRecord) -> CircuitResponse {
    CircuitResponse {
        id: record.id,
        cid: record.cid,
        status: record.status,
        provider_id: record.provider_id,
        type_id: record.type_id,
        tenant_id: record.tenant_id,
        provider_account_id: record.provider_account_id,
        termination_a_id: record.termination_a_id,
        termination_z_id: record.termination_z_id,
        install_date: record.install_date,
        termination_date: record.termination_date,
        commit_rate: record.commit_rate,
        description: record.description,
        comments: record.comments,
        distance: record.distance,
        distance_unit: record.distance_unit,
    }
}

fn map_bulk_circuit_result(result: BulkCircuitResult) -> BulkCircuitResponse {
    BulkCircuitResponse {
        created: result.created.into_iter().map(map_circuit).collect(),
        errors: result.errors,
    }
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `circuits.circuit` derives a
/// coarse public policy row and declares no attribute keys today; deriving keeps
/// a future typed key from being silently dropped from the read predicate.
fn declared_facets(token: &str) -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(token)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed Inventory row scope of one circuit read. No applicable read grant
/// is refused like the native collections; a hidden row reads as missing.
async fn circuit_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(CIRCUIT_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(state, context, CIRCUIT_CONTENT_TYPE, &facets)
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// The label scopes of one circuit collection read. Every reference class is
/// decided on its own through the canonical association helper, so a grant for
/// circuits never renders a reference name the caller cannot read. No grant for a
/// class stays the constant `Never` (label withheld).
#[derive(Default)]
struct CircuitLabelScopes {
    provider: Option<VisibilityPredicate>,
    circuit_type: Option<VisibilityPredicate>,
    tenant: Option<VisibilityPredicate>,
}

impl CircuitLabelScopes {
    fn borrow(&self) -> CircuitLabelVisibility<'_> {
        CircuitLabelVisibility {
            provider: self.provider.as_ref(),
            circuit_type: self.circuit_type.as_ref(),
            tenant: self.tenant.as_ref(),
        }
    }
}

async fn circuit_label_scopes(
    state: &AppState,
    context: &RequestContext,
) -> Result<CircuitLabelScopes, AppError> {
    let policy_context: InventoryReadPolicyContext =
        resolve_inventory_read_context(state, context).await?;
    let mut host_visibility = HostVisibility::default();
    let provider = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        PROVIDER_CONTENT_TYPE,
    )
    .await?;
    let circuit_type = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        CIRCUIT_TYPE_CONTENT_TYPE,
    )
    .await?;
    let tenant = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        CIRCUIT_TENANT_CONTENT_TYPE,
    )
    .await?;
    Ok(CircuitLabelScopes {
        provider: (!provider.is_always()).then_some(provider),
        circuit_type: (!circuit_type.is_always()).then_some(circuit_type),
        tenant: (!tenant.is_always()).then_some(tenant),
    })
}

/// List circuits.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/circuits",
    tag = "inventory",
    params(CircuitListQuery),
    responses(
        (status = 200, description = "Circuits", body = InventoryListEnvelope<CircuitListItemResponse>),
        (status = "4XX", description = "Circuit list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_circuits(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<CircuitListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match circuit_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let labels = match circuit_label_scopes(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let provider_ids = match parse_csv_uuids(query.provider_id.as_deref(), "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let tenant_ids = match parse_csv_uuids(query.tenant_id.as_deref(), "tenant_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let type_ids = match parse_csv_uuids(query.type_id.as_deref(), "type_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let status = parse_csv_strings(query.status.as_deref());
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        CIRCUIT_COLUMNS,
    ) {
        Ok(sort) => sort,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    match state
        .repositories
        .circuits
        .list_hydrated(CircuitListParams {
            limit: query.limit,
            offset: query.offset,
            provider_ids,
            tenant_ids,
            type_ids,
            status,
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
            let items: Vec<CircuitListItemResponse> =
                records.into_iter().map(map_circuit_list_item).collect();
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

/// Get a circuit.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/circuits/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Circuit id"),
    ),
    responses(
        (status = 200, description = "Circuit", body = CircuitResponse),
        (status = 404, description = "Circuit not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Circuit get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_circuit(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match circuit_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .circuits
        .get_by_id(id, visibility.as_ref())
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_circuit(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Circuit not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a circuit.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/circuits",
    tag = "inventory",
    request_body = CircuitCreatePayload,
    responses(
        (status = 201, description = "Circuit created", body = CircuitResponse),
        (status = "4XX", description = "Circuit create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_circuit(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CircuitCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let cid = match parse_required_string(&payload.cid, "cid") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let provider_id = match parse_uuid(&payload.provider_id, "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let type_id = match parse_uuid(&payload.type_id, "type_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let tenant_id = match parse_optional_uuid(payload.tenant_id.clone(), "tenant_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let provider_account_id =
        match parse_optional_uuid(payload.provider_account_id.clone(), "provider_account_id") {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    let termination_a_id =
        match parse_optional_uuid(payload.termination_a_id.clone(), "termination_a_id") {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    let termination_z_id =
        match parse_optional_uuid(payload.termination_z_id.clone(), "termination_z_id") {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };

    let new_circuit = NewCircuit {
        id: Uuid::now_v7(),
        cid,
        status: payload.status,
        provider_id,
        type_id,
        tenant_id,
        provider_account_id,
        termination_a_id,
        termination_z_id,
        install_date: payload.install_date,
        termination_date: payload.termination_date,
        commit_rate: payload.commit_rate,
        description: payload.description,
        comments: payload.comments,
        distance: payload.distance,
        distance_unit: payload.distance_unit,
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .circuits
        .create(&new_circuit, &mut access)
        .await
    {
        Ok(record) => (StatusCode::CREATED, Json(map_circuit(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a circuit.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/circuits/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Circuit id"),
    ),
    request_body = CircuitUpdatePayload,
    responses(
        (status = 200, description = "Circuit updated", body = CircuitResponse),
        (status = 404, description = "Circuit not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Circuit update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_circuit(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<CircuitUpdatePayload>,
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
    let type_id = match parse_optional_uuid(payload.type_id.clone(), "type_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let tenant_id = match parse_optional_uuid(payload.tenant_id.clone(), "tenant_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let provider_account_id =
        match parse_optional_uuid(payload.provider_account_id.clone(), "provider_account_id") {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    let termination_a_id =
        match parse_optional_uuid(payload.termination_a_id.clone(), "termination_a_id") {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    let termination_z_id =
        match parse_optional_uuid(payload.termination_z_id.clone(), "termination_z_id") {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };

    let changes = UpdateCircuit {
        cid: payload.cid,
        status: payload.status,
        provider_id,
        type_id,
        tenant_id,
        provider_account_id,
        termination_a_id,
        termination_z_id,
        install_date: payload.install_date,
        termination_date: payload.termination_date,
        commit_rate: payload.commit_rate,
        description: payload.description,
        comments: payload.comments,
        distance: payload.distance,
        distance_unit: payload.distance_unit,
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .circuits
        .update(id, &changes, &mut access)
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_circuit(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Circuit not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a circuit.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/circuits/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Circuit id"),
    ),
    responses(
        (status = 204, description = "Circuit deleted"),
        (status = "4XX", description = "Circuit delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_circuit(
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
    // The canonical writer decides `Delete` on this requested identity inside
    // its transaction; the route keeps no separate authority preflight. A
    // missing row stays the existing authorized zero-row `204`.
    let mut access = MutationAccess::new(&state, &request_context);
    match state.repositories.circuits.delete(id, &mut access).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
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

/// Bulk-create circuits.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/circuits/bulk",
    tag = "inventory",
    request_body = CircuitBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk circuit create result", body = BulkCircuitResponse),
        (status = "4XX", description = "Bulk circuit create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk circuit create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_circuits(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CircuitBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let mut items = Vec::new();
    for (index, p) in payload.items.into_iter().enumerate() {
        let cid = match parse_required_string(&p.cid, "cid") {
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
        let type_id = match parse_uuid(&p.type_id, "type_id") {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let tenant_id = match parse_optional_uuid(p.tenant_id.clone(), "tenant_id") {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let provider_account_id =
            match parse_optional_uuid(p.provider_account_id.clone(), "provider_account_id") {
                Ok(value) => value,
                Err(error) => {
                    return handle_app_error(AppError::Validation(format!(
                        "item {index}: {error:?}"
                    )));
                }
            };
        let termination_a_id =
            match parse_optional_uuid(p.termination_a_id.clone(), "termination_a_id") {
                Ok(value) => value,
                Err(error) => {
                    return handle_app_error(AppError::Validation(format!(
                        "item {index}: {error:?}"
                    )));
                }
            };
        let termination_z_id =
            match parse_optional_uuid(p.termination_z_id.clone(), "termination_z_id") {
                Ok(value) => value,
                Err(error) => {
                    return handle_app_error(AppError::Validation(format!(
                        "item {index}: {error:?}"
                    )));
                }
            };
        items.push(NewCircuit {
            id: Uuid::now_v7(),
            cid,
            status: p.status,
            provider_id,
            type_id,
            tenant_id,
            provider_account_id,
            termination_a_id,
            termination_z_id,
            install_date: p.install_date,
            termination_date: p.termination_date,
            commit_rate: p.commit_rate,
            description: p.description,
            comments: p.comments,
            distance: p.distance,
            distance_unit: p.distance_unit,
        });
    }

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .circuits
        .bulk_create(&items, &mut access)
        .await
    {
        Ok(result) => (StatusCode::OK, Json(map_bulk_circuit_result(result))).into_response(),
        Err(error) => handle_app_error(error),
    }
}
