//! Cables REST routes — typed read scope, the bundle label and the
//! transaction-bound mutation port.
//!
//! `dcim.cable` is a registered coarse public type: its row predicate is the
//! identity and the `object_type` discriminator only. `bundle_name` is a public
//! reference label of `dcim.cablebundle` with its own `Read`, so a page resolves it
//! through the caller's per-type predicate and a hidden bundle renders a null name
//! beside its structural `bundle_id`. Cable terminations are the component rows'
//! `cable_id`/`cable_end` fields; this router never writes the front/rear
//! portmapping.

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
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    BulkCableResult, CABLE_COLUMNS, CableFilter, CableRecord, CableRepository, NewCable,
    UpdateCable, lookup_content_type_id, parse_csv_uuids, parse_id_filter,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_strings};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;

use super::super::InventoryListEnvelope;
use super::super::association_access::resolve_association_refs;

const CABLE_CONTENT_TYPE: &str = "dcim.cable";

#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct CableListQuery {
    pub bundle_id: Option<String>,
    /// Comma-separated resource UUIDs (maximum 100). An empty value matches no rows.
    pub ids: Option<String>,
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
    pub status: Option<String>,
    pub length_unit: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CableCreatePayload {
    pub bundle_id: Option<Uuid>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
    pub status: Option<String>,
    pub label: Option<String>,
    pub color: Option<String>,
    pub length: Option<f64>,
    pub length_unit: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CableUpdatePayload {
    #[serde(
        default,
        deserialize_with = "piping_contracts::nullable_patch::deserialize_nullable_patch"
    )]
    pub bundle_id: Option<Option<Uuid>>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
    pub status: Option<String>,
    pub label: Option<String>,
    pub color: Option<String>,
    pub length: Option<f64>,
    pub length_unit: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CableBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<CableCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CableResponse {
    pub bundle_id: Option<Uuid>,
    pub bundle_name: Option<String>,
    pub id: Uuid,
    #[serde(rename = "type")]
    pub type_: Option<String>,
    pub status: String,
    pub label: Option<String>,
    pub color: Option<String>,
    pub length: Option<f64>,
    pub length_unit: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkCableResponse {
    pub created: Vec<CableResponse>,
    pub errors: Vec<String>,
}

fn map_cable(record: CableRecord) -> CableResponse {
    CableResponse {
        bundle_id: record.bundle_id,
        bundle_name: record.bundle_name,
        id: record.id,
        type_: record.type_,
        status: record.status,
        label: record.label,
        color: record.color,
        length: record.length,
        length_unit: record.length_unit,
    }
}

fn map_bulk_cable_result(result: BulkCableResult) -> BulkCableResponse {
    BulkCableResponse {
        created: result.created.into_iter().map(map_cable).collect(),
        errors: result.errors,
    }
}

fn read_predicate(decision: InventoryReadVisibility) -> Result<VisibilityPredicate, AppError> {
    match decision {
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
    }
}

/// The typed Inventory row scope of one cable read. The class is coarse, so only
/// the identity and the `dcim.cable` discriminator are representable.
fn cable_read_predicate(
    policy_context: &crate::api::connection_target_visibility::InventoryReadPolicyContext,
) -> Result<VisibilityPredicate, AppError> {
    // Derive facets from the registry; never invent keys.
    let facets: Vec<Facet> = content_type::inventory_type_attribute_keys(CABLE_CONTENT_TYPE)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect();
    read_predicate(policy_context.compile(CABLE_CONTENT_TYPE, &facets)?)
}

/// Render the bundle label of one page through the caller's per-type predicate. A
/// hidden or missing bundle keeps its structural id and loses only the name.
async fn apply_bundle_names(
    state: &AppState,
    context: &RequestContext,
    records: &mut [CableRecord],
) -> Result<(), AppError> {
    if records.iter().all(|record| record.bundle_id.is_none()) {
        return Ok(());
    }
    let type_id = lookup_content_type_id(&state.db_pool, "dcim", "cablebundle")
        .await?
        .ok_or_else(|| AppError::Internal("Cable bundle content type is not seeded".to_string()))?;
    let pairs: Vec<(Uuid, Uuid)> = records
        .iter()
        .filter_map(|record| record.bundle_id)
        .map(|bundle_id| (type_id, bundle_id))
        .collect();
    let refs = resolve_association_refs(state, context, &pairs).await?;
    for record in records {
        let Some(bundle_id) = record.bundle_id else {
            continue;
        };
        record.bundle_name = refs
            .get(&(type_id, bundle_id))
            .and_then(|reference| reference.label.clone());
    }
    Ok(())
}

/// List cables.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/cables",
    tag = "inventory",
    params(CableListQuery),
    responses(
        (status = 200, description = "Cables; requires read access to dcim.cable rows. The bundle_name label is rendered only when the bundle is readable", body = InventoryListEnvelope<CableResponse>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory read denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_cables(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<CableListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let read_context = match resolve_inventory_read_context(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match cable_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let ids = match parse_id_filter(query.ids.as_deref()) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let bundle_id = match parse_csv_uuids(query.bundle_id.as_deref(), "bundle_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let resolved_offset = clamp_offset(query.offset);
    let sort =
        match SortSpec::parse_columns(query.sort.as_deref(), query.order.as_deref(), CABLE_COLUMNS)
        {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    let filter = CableFilter {
        bundle_id,
        ids,
        search: piping_inventory_domain::shared::list_query::search_pattern(
            query.search.as_deref(),
        ),
        type_: parse_csv_strings(query.type_.as_deref()),
        status: parse_csv_strings(query.status.as_deref()),
        length_unit: parse_csv_strings(query.length_unit.as_deref()),
        visibility: (!visibility.is_always()).then_some(visibility),
    };
    match state
        .repositories
        .cables
        .list(filter, query.limit, query.offset, sort)
        .await
    {
        Ok((mut records, total)) => {
            if let Err(error) = apply_bundle_names(&state, &request_context, &mut records).await {
                return handle_app_error(error);
            }
            let items: Vec<CableResponse> = records.into_iter().map(map_cable).collect();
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

/// Get a cable.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/cables/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Cable ID"),
    ),
    responses(
        (status = 200, description = "Cable", body = CableResponse),
        (status = 403, description = "Inventory read denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Cable not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_cable(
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
    let visibility = match cable_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match id.parse::<Uuid>() {
        Ok(v) => v,
        Err(_) => return handle_app_error(AppError::Validation("invalid id".to_string())),
    };
    match state
        .repositories
        .cables
        .get_visible_by_id(id, &visibility)
        .await
    {
        Ok(Some(record)) => {
            let mut records = [record];
            if let Err(error) = apply_bundle_names(&state, &request_context, &mut records).await {
                return handle_app_error(error);
            }
            let [record] = records;
            (StatusCode::OK, Json(map_cable(record))).into_response()
        }
        Ok(None) => handle_app_error(AppError::NotFound("Cable not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a cable.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/cables",
    tag = "inventory",
    request_body = CableCreatePayload,
    responses(
        (status = 201, description = "Cable created", body = CableResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory write denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_cable(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CableCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let new_cable = NewCable {
        bundle_id: payload.bundle_id,
        id: Uuid::now_v7(),
        type_: payload.type_,
        status: payload.status,
        label: payload.label,
        color: payload.color,
        length: payload.length,
        length_unit: payload.length_unit,
    };

    match state
        .repositories
        .cables
        .create(
            &new_cable,
            &mut MutationAccess::new(&state, &request_context),
        )
        .await
    {
        Ok(record) => (StatusCode::CREATED, Json(map_cable(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a cable.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/cables/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Cable ID"),
    ),
    request_body = CableUpdatePayload,
    responses(
        (status = 200, description = "Cable updated", body = CableResponse),
        (status = 403, description = "Inventory write denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Cable not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_cable(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<CableUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match id.parse::<Uuid>() {
        Ok(v) => v,
        Err(_) => return handle_app_error(AppError::Validation("invalid id".to_string())),
    };

    let changes = UpdateCable {
        bundle_id: payload.bundle_id,
        type_: payload.type_,
        status: payload.status,
        label: payload.label,
        color: payload.color,
        length: payload.length,
        length_unit: payload.length_unit,
    };

    match state
        .repositories
        .cables
        .update(
            id,
            &changes,
            &mut MutationAccess::new(&state, &request_context),
        )
        .await
    {
        Ok(Some(record)) => (StatusCode::OK, Json(map_cable(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Cable not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a cable.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/cables/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Cable ID"),
    ),
    responses(
        (status = 204, description = "Cable deleted"),
        (status = 403, description = "Inventory write denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_cable(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let id = match id.parse::<Uuid>() {
        Ok(v) => v,
        Err(_) => return handle_app_error(AppError::Validation("invalid id".to_string())),
    };
    match state
        .repositories
        .cables
        .delete(id, &mut MutationAccess::new(&state, &request_context))
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create cables.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/cables/bulk",
    tag = "inventory",
    request_body = CableBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk cable create result", body = BulkCableResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_cables(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CableBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let items: Vec<NewCable> = payload
        .items
        .into_iter()
        .map(|p| NewCable {
            bundle_id: p.bundle_id,
            id: Uuid::now_v7(),
            type_: p.type_,
            status: p.status,
            label: p.label,
            color: p.color,
            length: p.length,
            length_unit: p.length_unit,
        })
        .collect();

    match state
        .repositories
        .cables
        .bulk_create(&items, &mut MutationAccess::new(&state, &request_context))
        .await
    {
        Ok(result) => (StatusCode::OK, Json(map_bulk_cable_result(result))).into_response(),
        Err(error) => handle_app_error(error),
    }
}
