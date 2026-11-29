//! Circuit types REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `CircuitTypeRepository` on `AppState`. Reads are scoped by the caller's typed
//! Inventory row predicate, and every mutation is decided by the canonical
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
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::derive_slug;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    CIRCUIT_TYPE_COLUMNS, CIRCUIT_TYPE_CONTENT_TYPE, CircuitTypeCustomFieldMerge,
    CircuitTypeListParams, CircuitTypeRecord, CircuitTypeRepository, MergedCustomFields,
    NewCircuitType, UpdateCircuitType,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_uuids};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;

use super::super::{
    InventoryListEnvelope, masked_custom_fields, masked_custom_fields_page, parse_required_string,
    parse_uuid, validate_subject_custom_fields,
};

/// Query parameters for circuit type listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct CircuitTypeListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub owner_id: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CircuitTypeCreatePayload {
    pub name: String,
    pub slug: Option<String>,
    pub color: Option<String>,
    pub description: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CircuitTypeUpdatePayload {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub color: Option<String>,
    pub description: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CircuitTypeBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<CircuitTypeCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CircuitTypeResponse {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub color: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkCircuitTypeResponse {
    pub created: Vec<CircuitTypeResponse>,
    pub errors: Vec<String>,
}

fn map_circuit_type(record: CircuitTypeRecord) -> CircuitTypeResponse {
    CircuitTypeResponse {
        id: record.id,
        name: record.name,
        slug: record.slug,
        color: record.color,
        description: record.description,
        owner_id: record.owner_id,
        custom_fields: record.custom_fields,
    }
}

fn resolve_slug(slug: Option<String>, name: &str) -> String {
    slug.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| derive_slug(name))
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `circuits.circuittype`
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

/// The typed Inventory row scope of one circuit-type read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
async fn circuit_type_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(CIRCUIT_TYPE_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(state, context, CIRCUIT_TYPE_CONTENT_TYPE, &facets)
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// The canonical custom-field owner borrowed by the circuit-type writer.
///
/// The merge of one update payload into the stored document is the
/// custom-field service's job; the writer only lends it the capability. The
/// service is called from inside the write transaction, after the locked
/// preimage and the `Update` decision, so the required-field completeness and
/// default-value checks it performs can never answer an unauthorized caller with
/// a validation error that reflects stored state.
struct RouteCustomFieldMerge<'a> {
    state: &'a AppState,
}

impl CircuitTypeCustomFieldMerge for RouteCustomFieldMerge<'_> {
    fn merge<'a>(
        &'a self,
        id: Uuid,
        stored: &'a serde_json::Value,
        incoming: serde_json::Value,
    ) -> futures_util::future::BoxFuture<'a, Result<MergedCustomFields, AppError>> {
        Box::pin(async move {
            let outcome = validate_subject_custom_fields(
                self.state,
                CIRCUIT_TYPE_CONTENT_TYPE,
                Some(incoming),
                piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
                    existing_values: stored.clone(),
                    entity_id: Some(id),
                    require_complete: true,
                    ..Default::default()
                },
            )
            .await?;
            let secret_intents = self
                .state
                .services
                .custom_field_values
                .prepare_secret_intents(id, outcome.secret_intents)?;
            Ok(MergedCustomFields {
                custom_fields: outcome.custom_field_data,
                secret_intents,
            })
        })
    }
}

/// One masked circuit type: the stored custom-field map is replaced with the
/// canonical masked view, and the persisted column is never rewritten.
async fn mask_one(
    state: &AppState,
    mut record: CircuitTypeRecord,
) -> Result<CircuitTypeResponse, AppError> {
    let raw = record
        .custom_fields
        .clone()
        .unwrap_or(serde_json::Value::Null);
    record.custom_fields =
        Some(masked_custom_fields(state, CIRCUIT_TYPE_CONTENT_TYPE, record.id, &raw).await?);
    Ok(map_circuit_type(record))
}

/// One batched canonical masking pass for the whole page or bulk batch: secret
/// values are never returned raw, and the stored column is untouched. The
/// records stay owned by the caller so a failed projection can still report the
/// ids it already committed.
async fn mask_page(state: &AppState, items: &mut [CircuitTypeRecord]) -> Result<(), AppError> {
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
    let masked = masked_custom_fields_page(state, CIRCUIT_TYPE_CONTENT_TYPE, values).await?;
    for (item, view) in items.iter_mut().zip(masked) {
        item.custom_fields = Some(view);
    }
    Ok(())
}

/// List circuit types.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/circuit-types",
    tag = "inventory",
    params(CircuitTypeListQuery),
    responses(
        (status = 200, description = "Circuit types", body = InventoryListEnvelope<CircuitTypeResponse>),
        (status = "4XX", description = "Circuit type list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit type list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_circuit_types(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<CircuitTypeListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match circuit_type_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        CIRCUIT_TYPE_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let owner_ids = match parse_csv_uuids(query.owner_id.as_deref(), "owner_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .circuit_types
        .list(CircuitTypeListParams {
            limit: query.limit,
            offset: query.offset,
            owner_ids: &owner_ids,
            search: piping_inventory_domain::shared::list_query::search_pattern(
                query.search.as_deref(),
            ),
            sort,
            visibility: visibility.as_ref(),
        })
        .await
    {
        Ok((mut records, total)) => match mask_page(&state, &mut records).await {
            Ok(()) => (
                StatusCode::OK,
                Json(InventoryListEnvelope {
                    items: records.into_iter().map(map_circuit_type).collect(),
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

/// Get a circuit type.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/circuit-types/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Circuit type id"),
    ),
    responses(
        (status = 200, description = "Circuit type", body = CircuitTypeResponse),
        (status = 404, description = "Circuit type not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Circuit type get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit type get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_circuit_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match circuit_type_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .circuit_types
        .get_by_id(id, visibility.as_ref())
        .await
    {
        Ok(Some(record)) => match mask_one(&state, record).await {
            Ok(body) => (StatusCode::OK, Json(body)).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Circuit type not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a circuit type.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/circuit-types",
    tag = "inventory",
    request_body = CircuitTypeCreatePayload,
    responses(
        (status = 201, description = "Circuit type created", body = CircuitTypeResponse),
        (status = "4XX", description = "Circuit type create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit type create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_circuit_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CircuitTypeCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let name = match parse_required_string(&payload.name, "name") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let slug = resolve_slug(payload.slug, &name);
    let custom_field_outcome = match validate_subject_custom_fields(
        &state,
        CIRCUIT_TYPE_CONTENT_TYPE,
        payload.custom_fields,
        piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
            require_complete: true,
            ..Default::default()
        },
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => return handle_app_error(error),
    };

    let new_circuit_type = NewCircuitType {
        id: Uuid::now_v7(),
        name,
        slug,
        color: payload.color,
        description: payload.description,
        owner_id: None,
        custom_fields: Some(custom_field_outcome.custom_field_data.clone()),
    };
    let inputs = match state
        .services
        .custom_field_values
        .prepare_secret_intents(new_circuit_type.id, custom_field_outcome.secret_intents)
    {
        Ok(inputs) => inputs,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .circuit_types
        .create(&new_circuit_type, inputs, &mut access)
        .await
    {
        Ok(record) => match mask_one(&state, record).await {
            Ok(body) => (StatusCode::CREATED, Json(body)).into_response(),
            Err(error) => handle_app_error(error),
        },
        Err(error) => handle_app_error(error),
    }
}

/// Update a circuit type.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/circuit-types/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Circuit type id"),
    ),
    request_body = CircuitTypeUpdatePayload,
    responses(
        (status = 200, description = "Circuit type updated", body = CircuitTypeResponse),
        (status = 404, description = "Circuit type not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Circuit type update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit type update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_circuit_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<CircuitTypeUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    // The custom-field payload is merged against the stored document inside the
    // write transaction: the repository takes the row lock and the `Update`
    // decision first, then borrows the custom-field service for the merge. The
    // route therefore reads no stored state and takes no preflight decision.
    let changes = UpdateCircuitType {
        name: payload.name,
        slug: payload.slug,
        color: payload.color,
        description: payload.description,
    };
    let merge = RouteCustomFieldMerge { state: &state };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .circuit_types
        .update(id, &changes, payload.custom_fields, &merge, &mut access)
        .await
    {
        Ok(Some(record)) => match mask_one(&state, record).await {
            Ok(body) => (StatusCode::OK, Json(body)).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Circuit type not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a circuit type.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/circuit-types/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Circuit type id"),
    ),
    responses(
        (status = 204, description = "Circuit type deleted"),
        (status = "4XX", description = "Circuit type delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Circuit type delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_circuit_type(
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
        .circuit_types
        .delete(id, &mut access)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}

/// Bulk-create circuit types.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/circuit-types/bulk",
    tag = "inventory",
    request_body = CircuitTypeBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk circuit type create result", body = BulkCircuitTypeResponse),
        (status = "4XX", description = "Bulk circuit type create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk circuit type create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_circuit_types(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CircuitTypeBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let mut items = Vec::new();
    let mut inputs = std::collections::HashMap::new();
    for (index, p) in payload.items.into_iter().enumerate() {
        let name = match parse_required_string(&p.name, "name") {
            Ok(value) => value,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let slug = resolve_slug(p.slug, &name);
        let custom_field_outcome = match validate_subject_custom_fields(
            &state,
            CIRCUIT_TYPE_CONTENT_TYPE,
            p.custom_fields,
            piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
                require_complete: true,
                ..Default::default()
            },
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let item = NewCircuitType {
            id: Uuid::now_v7(),
            name,
            slug,
            color: p.color,
            description: p.description,
            owner_id: None,
            custom_fields: Some(custom_field_outcome.custom_field_data.clone()),
        };
        match state
            .services
            .custom_field_values
            .prepare_secret_intents(item.id, custom_field_outcome.secret_intents)
        {
            Ok(item_inputs) => {
                if !item_inputs.is_empty() {
                    inputs.insert(item.id, item_inputs);
                }
                items.push(item);
            }
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        }
    }

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .circuit_types
        .bulk_create(&items, inputs, &mut access)
        .await
    {
        Ok(mut result) => {
            let errors = std::mem::take(&mut result.errors);
            let mut created = std::mem::take(&mut result.created);
            if let Err(error) = mask_page(&state, &mut created).await {
                // The rows are already committed, so a projection failure must
                // not read as "nothing was created": report the committed ids
                // and the per-item outcomes instead of a bare server error.
                tracing::error!(%error, "Circuit type bulk projection failed after writes");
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
            (
                StatusCode::OK,
                Json(BulkCircuitTypeResponse {
                    created: created.into_iter().map(map_circuit_type).collect(),
                    errors,
                }),
            )
                .into_response()
        }
        Err(error) => handle_app_error(error),
    }
}
