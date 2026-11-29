//! Inventory item roles REST routes — full CRUD + bulk through typed read scopes
//! and the transaction-bound mutation port.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `InventoryItemRoleRepository` on `AppState`. `dcim.inventoryitemrole` is a
//! registered coarse type, so the row predicate carries the identity and the
//! discriminator only. `owner_id` is not authored by the public payload and
//! `owner_name` is the stored admin-owned `users_owner` name of the readable row.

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
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::inventory_item_role_repository::NewInventoryItemRoleWithIntents;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::derive_slug;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    BulkInventoryItemRoleResult, INVENTORY_ITEM_ROLE_COLUMNS, InventoryItemRoleRecord,
    InventoryItemRoleRepository, NewInventoryItemRole, UpdateInventoryItemRole,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_uuids};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{
    InventoryListEnvelope, mask_inventory_projection_page, masked_inventory_response,
    parse_required_string, parse_uuid, validate_and_split_custom_fields,
    validate_subject_custom_fields,
};

const INVENTORY_ITEM_ROLE_CONTENT_TYPE: &str = "dcim.inventoryitemrole";

/// Query parameters for inventory item role listing.
#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct InventoryItemRoleListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub owner_id: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct InventoryItemRoleCreatePayload {
    pub name: String,
    pub slug: Option<String>,
    pub color: Option<String>,
    pub description: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct InventoryItemRoleUpdatePayload {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub color: Option<String>,
    pub description: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct InventoryItemRoleBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<InventoryItemRoleCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct InventoryItemRoleResponse {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub color: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub owner_name: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkInventoryItemRoleResponse {
    pub created: Vec<InventoryItemRoleResponse>,
    pub errors: Vec<String>,
}

fn map_inventory_item_role(record: InventoryItemRoleRecord) -> InventoryItemRoleResponse {
    InventoryItemRoleResponse {
        id: record.id,
        name: record.name,
        slug: record.slug,
        color: record.color,
        description: record.description,
        owner_id: record.owner_id,
        owner_name: record.owner_name,
        custom_fields: record.custom_fields,
    }
}

super::super::impl_inventory_custom_fields!(InventoryItemRoleResponse, "dcim.inventoryitemrole");

fn map_bulk_inventory_item_role_result(
    result: BulkInventoryItemRoleResult,
) -> BulkInventoryItemRoleResponse {
    BulkInventoryItemRoleResponse {
        created: result
            .created
            .into_iter()
            .map(map_inventory_item_role)
            .collect(),
        errors: result.errors,
    }
}

fn resolve_slug(slug: Option<String>, name: &str) -> String {
    slug.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| derive_slug(name))
}

/// The facets of one Inventory class, derived from the content-type registry
/// rather than restated here. `dcim.inventoryitemrole` is a coarse public policy
/// row and declares no attribute keys today.
fn declared_facets(token: &str) -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(token)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed Inventory row scope of one inventory-item-role read. No applicable
/// read grant is refused like the native collections; a hidden row reads as
/// missing.
async fn inventory_item_role_read_predicate(
    state: &AppState,
    context: &RequestContext,
) -> Result<VisibilityPredicate, AppError> {
    let facets = declared_facets(INVENTORY_ITEM_ROLE_CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(
        state,
        context,
        INVENTORY_ITEM_ROLE_CONTENT_TYPE,
        &facets,
    )
    .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
    }
}

/// List inventory item roles.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/inventory-item-roles",
    tag = "inventory",
    params(InventoryItemRoleListQuery),
    responses(
        (status = 200, description = "Inventory item roles", body = InventoryListEnvelope<InventoryItemRoleResponse>),
        (status = "4XX", description = "Inventory item role list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Inventory item role list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_inventory_item_roles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<InventoryItemRoleListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match inventory_item_role_read_predicate(&state, &request_context).await {
        Ok(predicate) => (!predicate.is_always()).then_some(predicate),
        Err(error) => return handle_app_error(error),
    };

    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        INVENTORY_ITEM_ROLE_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let owner_id = match parse_csv_uuids(query.owner_id.as_deref(), "owner_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .inventory_item_roles
        .list(
            visibility.as_ref(),
            query.limit,
            query.offset,
            &owner_id,
            piping_inventory_domain::shared::list_query::search_pattern(query.search.as_deref()),
            sort,
        )
        .await
    {
        Ok((records, total)) => {
            let mut items: Vec<InventoryItemRoleResponse> =
                records.into_iter().map(map_inventory_item_role).collect();
            if let Err(error) = mask_inventory_projection_page(&state, &mut items).await {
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

/// Get an inventory item role.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/inventory-item-roles/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Inventory item role id"),
    ),
    responses(
        (status = 200, description = "Inventory item role", body = InventoryItemRoleResponse),
        (status = 404, description = "Inventory item role not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Inventory item role get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Inventory item role get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_inventory_item_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match inventory_item_role_read_predicate(&state, &request_context).await {
        Ok(predicate) => predicate,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .inventory_item_roles
        .get_visible_by_id(id, &visibility)
        .await
    {
        Ok(Some(record)) => {
            masked_inventory_response(&state, StatusCode::OK, map_inventory_item_role(record)).await
        }
        Ok(None) => handle_app_error(AppError::NotFound(
            "Inventory item role not found".to_string(),
        )),
        Err(error) => handle_app_error(error),
    }
}

/// Create an inventory item role.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/inventory-item-roles",
    tag = "inventory",
    request_body = InventoryItemRoleCreatePayload,
    responses(
        (status = 201, description = "Inventory item role created", body = InventoryItemRoleResponse),
        (status = "4XX", description = "Inventory item role create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Inventory item role create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_inventory_item_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<InventoryItemRoleCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let name = match parse_required_string(&payload.name, "name") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let slug = resolve_slug(payload.slug, &name);
    let outcome = match validate_and_split_custom_fields(
        &state,
        INVENTORY_ITEM_ROLE_CONTENT_TYPE,
        payload.custom_fields,
        true,
    )
    .await
    {
        Ok(Some(outcome)) => outcome,
        Ok(None) => {
            return handle_app_error(AppError::Internal(
                "Inventory item role custom-field validation returned no outcome".to_string(),
            ));
        }
        Err(error) => return handle_app_error(error),
    };

    let new_role = NewInventoryItemRole {
        id: Uuid::now_v7(),
        name,
        slug,
        color: payload.color,
        description: payload.description,
        owner_id: None,
        custom_fields: Some(outcome.custom_field_data),
    };
    let secret_intents = match state
        .services
        .custom_field_values
        .prepare_secret_intents(new_role.id, outcome.secret_intents)
    {
        Ok(intents) => intents,
        Err(error) => return handle_app_error(error),
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .inventory_item_roles
        .create(&new_role, secret_intents, &mut access)
        .await
    {
        Ok(record) => {
            masked_inventory_response(&state, StatusCode::CREATED, map_inventory_item_role(record))
                .await
        }
        Err(error) => handle_app_error(error),
    }
}

/// Update an inventory item role.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/inventory-item-roles/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Inventory item role id"),
    ),
    request_body = InventoryItemRoleUpdatePayload,
    responses(
        (status = 200, description = "Inventory item role updated", body = InventoryItemRoleResponse),
        (status = 404, description = "Inventory item role not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Inventory item role update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Inventory item role update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_inventory_item_role(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<InventoryItemRoleUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    // The payload's custom fields are merged into the stored map before the
    // write, so the merge base is captured here and re-checked under the row
    // lock: a concurrent custom-field or secret-reference write must not be
    // overwritten by this snapshot.
    let custom_fields_base = match state
        .repositories
        .inventory_item_roles
        .stored_custom_fields(id)
        .await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let writes_custom_fields = payload.custom_fields.is_some();
    let outcome = match validate_subject_custom_fields(
        &state,
        INVENTORY_ITEM_ROLE_CONTENT_TYPE,
        payload.custom_fields,
        piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
            existing_values: custom_fields_base.clone(),
            entity_id: Some(id),
            require_complete: true,
            ..Default::default()
        },
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => return handle_app_error(error),
    };

    let changes = UpdateInventoryItemRole {
        name: payload.name,
        slug: payload.slug,
        color: payload.color,
        description: payload.description,
        // A payload that carries no custom fields leaves the stored column and
        // its bindings untouched; only an explicit payload merges and writes it
        // back.
        custom_fields: writes_custom_fields.then_some(outcome.custom_field_data),
        custom_fields_base: writes_custom_fields.then_some(custom_fields_base),
    };
    let secret_intents = match state
        .services
        .custom_field_values
        .prepare_secret_intents(id, outcome.secret_intents)
    {
        Ok(intents) => intents,
        Err(error) => return handle_app_error(error),
    };

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .inventory_item_roles
        .update(id, &changes, secret_intents, &mut access)
        .await
    {
        Ok(Some(record)) => {
            masked_inventory_response(&state, StatusCode::OK, map_inventory_item_role(record)).await
        }
        Ok(None) => handle_app_error(AppError::NotFound(
            "Inventory item role not found".to_string(),
        )),
        Err(error) => handle_app_error(error),
    }
}

/// Delete an inventory item role.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/inventory-item-roles/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Inventory item role id"),
    ),
    responses(
        (status = 204, description = "Inventory item role deleted"),
        (status = "4XX", description = "Inventory item role delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Inventory item role delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_inventory_item_role(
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
        .inventory_item_roles
        .delete(id, &mut access)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create inventory item roles.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/inventory-item-roles/bulk",
    tag = "inventory",
    request_body = InventoryItemRoleBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk inventory item role create result", body = BulkInventoryItemRoleResponse),
        (status = "4XX", description = "Bulk inventory item role create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk inventory item role create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_inventory_item_roles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<InventoryItemRoleBulkCreatePayload>,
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
        let slug = resolve_slug(p.slug, &name);
        let outcome = match validate_and_split_custom_fields(
            &state,
            INVENTORY_ITEM_ROLE_CONTENT_TYPE,
            p.custom_fields,
            true,
        )
        .await
        {
            Ok(Some(outcome)) => outcome,
            Ok(None) => {
                return handle_app_error(AppError::Validation(format!(
                    "item {index}: custom-field validation returned no outcome"
                )));
            }
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let role = NewInventoryItemRole {
            id: Uuid::now_v7(),
            name,
            slug,
            color: p.color,
            description: p.description,
            owner_id: None,
            custom_fields: Some(outcome.custom_field_data),
        };
        let secret_intents = match state
            .services
            .custom_field_values
            .prepare_secret_intents(role.id, outcome.secret_intents)
        {
            Ok(intents) => intents,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        items.push(NewInventoryItemRoleWithIntents {
            role,
            secret_intents,
        });
    }

    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .inventory_item_roles
        .bulk_create(&items, &mut access)
        .await
    {
        Ok(result) => {
            let mut body = map_bulk_inventory_item_role_result(result);
            match mask_inventory_projection_page(&state, &mut body.created).await {
                Ok(()) => (StatusCode::OK, Json(body)).into_response(),
                Err(error) => handle_app_error(error),
            }
        }
        Err(error) => handle_app_error(error),
    }
}
