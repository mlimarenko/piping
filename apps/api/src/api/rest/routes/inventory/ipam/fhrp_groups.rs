use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    InventoryReadVisibility, resolve_inventory_read_context,
};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::permission_helpers::ensure_access_with_resource;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::custom_fields::CONTENT_TYPE_FHRP_GROUP;
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::vocabulary::{
    ATTR_OBJECT_TYPE, ATTR_PROTOCOL, INVENTORY_OBJECT_TYPE_FHRP_GROUP,
};
use piping_inventory_domain::access_control::domain::{
    Action, Facet, ResourceType, VisibilityPredicate,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::FhrpGroup;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::domain::ipam::fhrp_group::FhrpGroupRequest;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    FHRP_GROUP_COLUMNS, FhrpGroupFilter, FhrpGroupRepository,
};
use piping_inventory_domain::shared::list_query::{
    SortSpec, parse_csv_strings, parse_csv_uuids, search_pattern,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;

use super::super::{
    BulkCreateRequest, BulkCreateResponse, BulkCreatedBatch, InventoryListEnvelope,
    bump_host_config_cache_generation, finalize_bulk_created, parse_uuid, push_bulk_error,
    require_bulk_items, validate_and_split_custom_fields,
};

super::super::impl_inventory_custom_fields!(FhrpGroup, "ipam.fhrpgroup");

pub(crate) fn fhrp_group_attributes(group: &FhrpGroup) -> serde_json::Value {
    serde_json::json!({
        (ATTR_OBJECT_TYPE): INVENTORY_OBJECT_TYPE_FHRP_GROUP,
        (ATTR_PROTOCOL): group.protocol,
    })
}

pub(crate) async fn authorize_fhrp_group(
    state: &AppState,
    context: &RequestContext,
    action: Action,
    group: &FhrpGroup,
) -> Result<(), AppError> {
    state
        .services
        .policy_evaluation
        .ensure_access_with_attributes(
            context,
            action,
            ResourceType::Inventory,
            Some(&format!("inventory:{}", group.id)),
            Some(serde_json::from_value(fhrp_group_attributes(group))?),
        )
        .await
}

pub(crate) async fn load_authorized_fhrp_group(
    state: &AppState,
    context: &RequestContext,
    action: Action,
    id: Uuid,
) -> Result<FhrpGroup, AppError> {
    match state.repositories.fhrp_groups.get_by_id(id).await? {
        Some(group) => {
            authorize_fhrp_group(state, context, action, &group).await?;
            Ok(group)
        }
        None => {
            ensure_access_with_resource(
                state,
                context,
                action,
                ResourceType::Inventory,
                Some(&format!("inventory:{id}")),
            )
            .await?;
            Err(AppError::NotFound("FHRP group not found".into()))
        }
    }
}

/// The typed `Read × Inventory` row predicate of one FHRP-group request.
///
/// `ipam.fhrpgroup` declares `protocol`; it has no facet column, so the
/// predicate compiles against the row's JSON attributes. A request with no
/// Inventory read grant is a 403; a hidden row reads as missing.
async fn fhrp_group_read_predicate(
    state: &AppState,
    context: &RequestContext,
) -> Result<VisibilityPredicate, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let facets: Vec<Facet> =
        content_type::inventory_type_attribute_keys(INVENTORY_OBJECT_TYPE_FHRP_GROUP)
            .unwrap_or_default()
            .iter()
            .filter_map(|key| Facet::from_attribute_key(key))
            .collect();
    match policy_context.compile(INVENTORY_OBJECT_TYPE_FHRP_GROUP, &facets)? {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
    }
}

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct FhrpGroupListQuery {
    pub owner_id: Option<String>,
    pub protocol: Option<String>,
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[utoipa::path(
    get, path = "/api/v1/inventory/fhrp-groups",
    operation_id = "list_inventory_fhrp_groups", tag = "inventory",
    params(FhrpGroupListQuery),
    responses(
        (status = 200, description = "FHRP groups", body = InventoryListEnvelope<FhrpGroup>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory read denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_fhrp_groups(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<FhrpGroupListQuery>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, auth_context, &headers);
    let result = async {
        // The typed row decision replaces the per-row authorize/collection
        // preflight: an object-scoped grant renders exactly its own rows, and a
        // request with no Inventory read grant is refused.
        let predicate = fhrp_group_read_predicate(&state, &context).await?;
        let sort = SortSpec::parse_columns(
            query.sort.as_deref(),
            query.order.as_deref(),
            FHRP_GROUP_COLUMNS,
        )?;
        let owner_id = parse_csv_uuids(query.owner_id.as_deref(), "owner_id")?;
        let protocol = parse_csv_strings(query.protocol.as_deref());
        if protocol.iter().any(|value| {
            !matches!(
                value.as_str(),
                "vrrp2" | "vrrp3" | "carp" | "clusterxl" | "glbp" | "hsrp" | "other"
            )
        }) {
            return Err(AppError::Validation("Unsupported FHRP protocol".into()));
        }
        let filter = FhrpGroupFilter {
            owner_id,
            protocol,
            search: search_pattern(query.search.as_deref()),
            sort,
        };
        let (mut items, total) = state
            .repositories
            .fhrp_groups
            .list_paginated(
                query.limit,
                query.offset,
                &filter,
                (!predicate.is_always()).then_some(&predicate),
            )
            .await?;
        super::super::mask_inventory_projection_page(&state, &mut items).await?;
        Ok::<_, AppError>(InventoryListEnvelope {
            items,
            total,
            limit: clamp_limit(query.limit),
            offset: clamp_offset(query.offset),
        })
    }
    .await;
    match result {
        Ok(list) => Json(list).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(
    get, path = "/api/v1/inventory/fhrp-groups/{id}",
    operation_id = "get_inventory_fhrp_group", tag = "inventory",
    params(("id" = String, Path, description = "FHRP group ID")),
    responses(
        (status = 200, description = "FHRP group", body = FhrpGroup),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory read denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_fhrp_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, auth_context, &headers);
    let result = async {
        let id = parse_uuid(&id, "fhrp_group_id")?;
        let predicate = fhrp_group_read_predicate(&state, &context).await?;
        state
            .repositories
            .fhrp_groups
            .get_scoped(id, (!predicate.is_always()).then_some(&predicate))
            .await?
            .ok_or_else(|| AppError::NotFound("FHRP group not found".into()))
    }
    .await;
    match result {
        Ok(item) => super::super::masked_inventory_response(&state, StatusCode::OK, item).await,
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(
    post, path = "/api/v1/inventory/fhrp-groups",
    operation_id = "create_inventory_fhrp_group", tag = "inventory",
    request_body = FhrpGroupRequest,
    responses(
        (status = 201, description = "FHRP group created", body = FhrpGroup),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory create denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_fhrp_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(FhrpGroupRequest(mut item)): EnvelopeJson<FhrpGroupRequest>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let result = async {
        item.id = Uuid::now_v7();
        item.validate()?;
        let outcome = validate_and_split_custom_fields(
            &state,
            CONTENT_TYPE_FHRP_GROUP,
            item.custom_fields.take(),
            true,
        )
        .await?;
        item.custom_fields = outcome
            .as_ref()
            .map(|outcome| outcome.custom_field_data.clone());
        let inputs = state.services.custom_field_values.prepare_secret_intents(
            item.id,
            outcome
                .map(|outcome| outcome.secret_intents)
                .unwrap_or_default(),
        )?;
        let mut access = MutationAccess::new(&state, &context);
        state
            .repositories
            .fhrp_groups
            .create_with_secret_intents(&item, inputs, &mut access)
            .await
    }
    .await;
    match result {
        Ok(item) => {
            bump_host_config_cache_generation(&state).await;
            super::super::masked_inventory_response(&state, StatusCode::CREATED, item).await
        }
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(
    post, path = "/api/v1/inventory/fhrp-groups/bulk",
    operation_id = "bulk_create_inventory_fhrp_groups", tag = "inventory",
    request_body = BulkCreateRequest<FhrpGroupRequest>,
    responses(
        (status = 200, description = "Bulk FHRP group create result", body = BulkCreateResponse<FhrpGroup>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory create denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_fhrp_groups(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<FhrpGroupRequest>>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };
    let mut created = Vec::new();
    let mut created_indices = Vec::new();
    let mut errors = Vec::new();
    let mut wrote = false;
    let mut access = MutationAccess::new(&state, &context);
    for (index, FhrpGroupRequest(mut item)) in items.into_iter().enumerate() {
        item.id = Uuid::now_v7();
        if let Err(error) = item.validate() {
            push_bulk_error(&mut errors, index, error);
            continue;
        }
        let outcome = match validate_and_split_custom_fields(
            &state,
            CONTENT_TYPE_FHRP_GROUP,
            item.custom_fields.take(),
            true,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        item.custom_fields = outcome
            .as_ref()
            .map(|outcome| outcome.custom_field_data.clone());
        let inputs = match state.services.custom_field_values.prepare_secret_intents(
            item.id,
            outcome
                .map(|outcome| outcome.secret_intents)
                .unwrap_or_default(),
        ) {
            Ok(inputs) => inputs,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        match state
            .repositories
            .fhrp_groups
            .create_with_secret_intents(&item, inputs, &mut access)
            .await
        {
            Ok(stored) => {
                wrote = true;
                created.push(stored);
                created_indices.push(index);
            }
            Err(error) => push_bulk_error(&mut errors, index, error),
        }
    }
    finalize_bulk_created(
        &state,
        CONTENT_TYPE_FHRP_GROUP,
        BulkCreatedBatch {
            created: &mut created,
            created_indices: &created_indices,
            errors: &mut errors,
        },
        |item: &FhrpGroup| item.id,
        |item: &FhrpGroup| item.custom_fields.as_ref(),
        |item: &mut FhrpGroup, value| item.custom_fields = Some(value),
    )
    .await;
    // A post-commit read/masking failure still changed inventory.
    if wrote && created.is_empty() {
        bump_host_config_cache_generation(&state).await;
    }
    (StatusCode::OK, Json(BulkCreateResponse { created, errors })).into_response()
}

#[utoipa::path(
    put, path = "/api/v1/inventory/fhrp-groups/{id}",
    operation_id = "update_inventory_fhrp_group", tag = "inventory",
    params(("id" = String, Path, description = "FHRP group ID")),
    request_body = FhrpGroupRequest,
    responses(
        (status = 200, description = "FHRP group updated", body = FhrpGroup),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory update denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_fhrp_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(FhrpGroupRequest(mut item)): EnvelopeJson<FhrpGroupRequest>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let result = async {
        item.id = parse_uuid(&id, "fhrp_group_id")?;
        let outcome = validate_and_split_custom_fields(
            &state,
            CONTENT_TYPE_FHRP_GROUP,
            item.custom_fields.take(),
            false,
        )
        .await?;
        item.custom_fields = outcome
            .as_ref()
            .map(|outcome| outcome.custom_field_data.clone());
        let inputs = state.services.custom_field_values.prepare_secret_intents(
            item.id,
            outcome
                .map(|outcome| outcome.secret_intents)
                .unwrap_or_default(),
        )?;
        let mut access = MutationAccess::new(&state, &context);
        let updated = state
            .repositories
            .fhrp_groups
            .update_with_secret_intents(&item, inputs, &mut access)
            .await?
            .ok_or_else(|| AppError::NotFound("FHRP group not found".into()))?;
        bump_host_config_cache_generation(&state).await;
        Ok::<_, AppError>(updated)
    }
    .await;
    match result {
        Ok(item) => super::super::masked_inventory_response(&state, StatusCode::OK, item).await,
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(
    delete, path = "/api/v1/inventory/fhrp-groups/{id}",
    operation_id = "delete_inventory_fhrp_group", tag = "inventory",
    params(("id" = String, Path, description = "FHRP group ID")),
    responses(
        (status = 204, description = "FHRP group deleted"),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory delete denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_fhrp_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let result = async {
        let id = parse_uuid(&id, "fhrp_group_id")?;
        let mut access = MutationAccess::new(&state, &context);
        state.repositories.fhrp_groups.delete(id, &mut access).await
    }
    .await;
    match result {
        Ok(()) => {
            bump_host_config_cache_generation(&state).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => handle_app_error(error),
    }
}
