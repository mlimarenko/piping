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
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::FhrpGroupAssignment;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    FHRP_GROUP_ASSIGNMENT_COLUMNS, FhrpGroupAssignmentFilter, FhrpGroupAssignmentRepository,
};
use piping_inventory_domain::shared::list_query::{
    SortSpec, parse_csv_strings, parse_csv_uuids, search_pattern,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;

use super::super::{
    BulkCreateRequest, BulkCreateResponse, InventoryListEnvelope,
    bump_host_config_cache_generation, parse_uuid, push_bulk_error, require_bulk_items,
};

/// The canonical token of an FHRP group assignment row.
const FHRP_GROUP_ASSIGNMENT_CONTENT_TYPE: &str = "ipam.fhrpgroupassignment";

/// The typed `Read × Inventory` row predicate of one assignment request.
///
/// `ipam.fhrpgroupassignment` declares no attribute keys, so only the
/// discriminator and the row identity decide. A request with no Inventory read
/// grant is a 403; a hidden row reads as missing.
async fn fhrp_assignment_read_predicate(
    state: &AppState,
    context: &RequestContext,
) -> Result<VisibilityPredicate, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    // No declared key maps to a supported facet for this class.
    let facets: Vec<Facet> =
        content_type::inventory_type_attribute_keys(FHRP_GROUP_ASSIGNMENT_CONTENT_TYPE)
            .unwrap_or_default()
            .iter()
            .filter_map(|key| Facet::from_attribute_key(key))
            .collect();
    match policy_context.compile(FHRP_GROUP_ASSIGNMENT_CONTENT_TYPE, &facets)? {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
    }
}

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct FhrpGroupAssignmentListQuery {
    pub group_id: Option<String>,
    pub interface_id: Option<String>,
    pub interface_type: Option<String>,
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[utoipa::path(
    get, path = "/api/v1/inventory/fhrp-group-assignments",
    operation_id = "list_inventory_fhrp_group_assignments", tag = "inventory",
    params(FhrpGroupAssignmentListQuery),
    responses(
        (status = 200, description = "FHRP group assignments", body = InventoryListEnvelope<FhrpGroupAssignment>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory read denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_fhrp_group_assignments(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<FhrpGroupAssignmentListQuery>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, auth_context, &headers);
    let result = async {
        let predicate = fhrp_assignment_read_predicate(&state, &context).await?;
        let sort = SortSpec::parse_columns(
            query.sort.as_deref(),
            query.order.as_deref(),
            FHRP_GROUP_ASSIGNMENT_COLUMNS,
        )?;
        let group_id = parse_csv_uuids(query.group_id.as_deref(), "group_id")?;
        let interface_id = parse_csv_uuids(query.interface_id.as_deref(), "interface_id")?;
        let interface_type = parse_csv_strings(query.interface_type.as_deref());
        if interface_type.iter().any(|token| {
            !matches!(
                token.as_str(),
                "dcim.interface" | "virtualization.vminterface"
            )
        }) {
            return Err(AppError::Validation("Invalid interface_type".into()));
        }
        let filter = FhrpGroupAssignmentFilter {
            group_id,
            interface_id,
            interface_type,
            search: search_pattern(query.search.as_deref()),
            sort,
        };
        let (items, total) = state
            .repositories
            .fhrp_group_assignments
            .list_paginated(
                query.limit,
                query.offset,
                filter,
                (!predicate.is_always()).then_some(&predicate),
            )
            .await?;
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
    get, path = "/api/v1/inventory/fhrp-group-assignments/{id}",
    operation_id = "get_inventory_fhrp_group_assignment", tag = "inventory",
    params(("id" = String, Path, description = "FHRP group assignment ID")),
    responses(
        (status = 200, description = "FHRP group assignment", body = FhrpGroupAssignment),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory read denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_fhrp_group_assignment(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, auth_context, &headers);
    let result = async {
        let id = parse_uuid(&id, "fhrp_group_assignment_id")?;
        let predicate = fhrp_assignment_read_predicate(&state, &context).await?;
        state
            .repositories
            .fhrp_group_assignments
            .get_scoped(id, (!predicate.is_always()).then_some(&predicate))
            .await?
            .ok_or_else(|| AppError::NotFound("FHRP group assignment not found".into()))
    }
    .await;
    match result {
        Ok(item) => (StatusCode::OK, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(
    post, path = "/api/v1/inventory/fhrp-group-assignments",
    operation_id = "create_inventory_fhrp_group_assignment", tag = "inventory",
    request_body = FhrpGroupAssignment,
    responses(
        (status = 201, description = "FHRP group assignment created", body = FhrpGroupAssignment),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory create denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_fhrp_group_assignment(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(mut item): EnvelopeJson<FhrpGroupAssignment>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let result = async {
        item.id = Uuid::now_v7();
        item.validate()?;
        let mut access = MutationAccess::new(&state, &context);
        state
            .repositories
            .fhrp_group_assignments
            .create(&item, &mut access)
            .await
    }
    .await;
    match result {
        Ok(item) => {
            bump_host_config_cache_generation(&state).await;
            (StatusCode::CREATED, Json(item)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(
    post, path = "/api/v1/inventory/fhrp-group-assignments/bulk",
    operation_id = "bulk_create_inventory_fhrp_group_assignments", tag = "inventory",
    request_body = BulkCreateRequest<FhrpGroupAssignment>,
    responses(
        (status = 200, description = "Bulk FHRP group assignment create result", body = BulkCreateResponse<FhrpGroupAssignment>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory create denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_fhrp_group_assignments(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<FhrpGroupAssignment>>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };
    let mut created = Vec::new();
    let mut errors = Vec::new();
    let mut wrote = false;
    let mut access = MutationAccess::new(&state, &context);
    for (index, mut item) in items.into_iter().enumerate() {
        item.id = Uuid::now_v7();
        if let Err(error) = item.validate() {
            push_bulk_error(&mut errors, index, error);
            continue;
        }
        match state
            .repositories
            .fhrp_group_assignments
            .create(&item, &mut access)
            .await
        {
            Ok(stored) => {
                wrote = true;
                created.push(stored);
            }
            Err(error) => push_bulk_error(&mut errors, index, error),
        }
    }
    if wrote {
        bump_host_config_cache_generation(&state).await;
    }
    (StatusCode::OK, Json(BulkCreateResponse { created, errors })).into_response()
}

#[utoipa::path(
    put, path = "/api/v1/inventory/fhrp-group-assignments/{id}",
    operation_id = "update_inventory_fhrp_group_assignment", tag = "inventory",
    params(("id" = String, Path, description = "FHRP group assignment ID")),
    request_body = FhrpGroupAssignment,
    responses(
        (status = 200, description = "FHRP group assignment updated", body = FhrpGroupAssignment),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory update denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_fhrp_group_assignment(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(mut item): EnvelopeJson<FhrpGroupAssignment>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let result = async {
        item.id = parse_uuid(&id, "fhrp_group_assignment_id")?;
        let mut access = MutationAccess::new(&state, &context);
        let updated = state
            .repositories
            .fhrp_group_assignments
            .update(&item, &mut access)
            .await?
            .ok_or_else(|| AppError::NotFound("FHRP group assignment not found".into()))?;
        bump_host_config_cache_generation(&state).await;
        Ok::<_, AppError>(updated)
    }
    .await;
    match result {
        Ok(item) => (StatusCode::OK, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(
    delete, path = "/api/v1/inventory/fhrp-group-assignments/{id}",
    operation_id = "delete_inventory_fhrp_group_assignment", tag = "inventory",
    params(("id" = String, Path, description = "FHRP group assignment ID")),
    responses(
        (status = 204, description = "FHRP group assignment deleted"),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory delete denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_fhrp_group_assignment(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let result = async {
        let id = parse_uuid(&id, "fhrp_group_assignment_id")?;
        let mut access = MutationAccess::new(&state, &context);
        state
            .repositories
            .fhrp_group_assignments
            .delete(id, &mut access)
            .await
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
