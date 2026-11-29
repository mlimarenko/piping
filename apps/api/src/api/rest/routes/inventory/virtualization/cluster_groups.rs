use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use uuid::Uuid;

use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::request_context::{build_request_context, project_inventory_delete_error};
use crate::api::connection_target_visibility::{
    InventoryReadVisibility, resolve_typed_inventory_read_decision,
};
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::inventory::domain::ClusterGroup;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::virtualization::cluster_group_repository::{
    CLUSTER_GROUP_COLUMNS, CLUSTER_GROUP_CONTENT_TYPE,
};
use piping_inventory_domain::shared::list_query::SortSpec;
use piping_inventory_domain::errors::AppError;

use super::super::{
    BulkCreateRequest, BulkCreateResponse, ClusterGroupPayload, InventoryListEnvelope,
    bump_host_config_cache_generation, masked_custom_fields, masked_custom_fields_page,
    parse_required_string, parse_uuid, push_bulk_error, require_bulk_items,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ClusterGroupListQuery {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub search: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

/// The typed Inventory row scope of one cluster-group read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
async fn catalog_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    match resolve_typed_inventory_read_decision(state, context, CLUSTER_GROUP_CONTENT_TYPE, &[])
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// List cluster types.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/cluster_groups",
    tag = "inventory",
    params(ClusterGroupListQuery),
    responses(
        (status = 200, description = "Cluster types", body = InventoryListEnvelope<ClusterGroup>),
        (status = "4XX", description = "Cluster type list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Cluster type list failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_cluster_groups(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ClusterGroupListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match catalog_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let search = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("%{s}%"));
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        CLUSTER_GROUP_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let service = state.services.inventory_admin.clone();
    match service
        .list_cluster_groups(
            piping_inventory_domain::inventory::application::InventoryListQuery::new(
                query.limit,
                query.offset,
                search,
            )
            .with_sort(sort),
            visibility.as_ref(),
        )
        .await
    {
        Ok((mut items, total)) => {
            // One batched canonical masking pass for the whole page: secret
            // values are never returned raw, and the stored column is untouched.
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
            match masked_custom_fields_page(&state, CLUSTER_GROUP_CONTENT_TYPE, cf_entities).await {
                Ok(masked) => {
                    for (item, view) in items.iter_mut().zip(masked) {
                        item.custom_fields = Some(view);
                    }
                }
                Err(error) => return handle_app_error(error),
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

/// Get a cluster type.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/cluster_groups/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Cluster type id"),
    ),
    responses(
        (status = 200, description = "Cluster type", body = ClusterGroup),
        (status = 404, description = "Cluster type not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Cluster type get request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Cluster type get failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_cluster_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match catalog_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let cluster_group_id = match parse_uuid(&id, "cluster_group_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let service = state.services.inventory_admin.clone();
    match service
        .get_cluster_group(cluster_group_id, visibility.as_ref())
        .await
    {
        Ok(Some(mut cluster_group)) => {
            let raw = cluster_group
                .custom_fields
                .clone()
                .unwrap_or(serde_json::Value::Null);
            match masked_custom_fields(&state, CLUSTER_GROUP_CONTENT_TYPE, cluster_group.id, &raw)
                .await
            {
                Ok(view) => cluster_group.custom_fields = Some(view),
                Err(error) => return handle_app_error(error),
            }
            (StatusCode::OK, Json(cluster_group)).into_response()
        }
        Ok(None) => handle_app_error(AppError::NotFound("Cluster type not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a cluster type.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/cluster_groups",
    tag = "inventory",
    request_body = ClusterGroupPayload,
    responses(
        (status = 201, description = "Cluster type created", body = ClusterGroup),
        (status = "4XX", description = "Cluster type create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Cluster type create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_cluster_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ClusterGroupPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let name = match parse_required_string(&payload.name, "name") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let slug = match parse_required_string(&payload.slug, "slug") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let cluster_group = ClusterGroup {
        id: Uuid::now_v7(),
        external_id: None,
        name,
        slug,
        description: payload.description,
        piping_synced_at: None,
        ..Default::default()
    };
    let service = state.services.inventory_admin.clone();
    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        &state,
        &request_context,
    );
    match service
        .create_cluster_group(cluster_group.clone(), Vec::new(), &mut access)
        .await
    {
        Ok(mut stored) => {
            let raw = stored
                .custom_fields
                .clone()
                .unwrap_or(serde_json::Value::Null);
            match masked_custom_fields(&state, CLUSTER_GROUP_CONTENT_TYPE, stored.id, &raw).await {
                Ok(view) => stored.custom_fields = Some(view),
                Err(error) => return handle_app_error(error),
            }
            bump_host_config_cache_generation(&state).await;
            (StatusCode::CREATED, Json(stored)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create cluster types.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/cluster_groups/bulk",
    tag = "inventory",
    request_body = BulkCreateRequest<ClusterGroupPayload>,
    responses(
        (status = 200, description = "Bulk cluster type create result", body = BulkCreateResponse<ClusterGroup>),
        (status = "4XX", description = "Bulk cluster type create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Bulk cluster type create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_cluster_groups(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<ClusterGroupPayload>>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };

    let service = state.services.inventory_admin.clone();
    let mut created = Vec::new();
    let mut errors = Vec::new();

    for (index, payload) in items.into_iter().enumerate() {
        let name = match parse_required_string(&payload.name, "name") {
            Ok(value) => value,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        let slug = match parse_required_string(&payload.slug, "slug") {
            Ok(value) => value,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        let cluster_group = ClusterGroup {
            id: Uuid::now_v7(),
            external_id: None,
            name,
            slug,
            description: payload.description,
            piping_synced_at: None,
            ..Default::default()
        };

        let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
            &state,
            &request_context,
        );
        match service
            .create_cluster_group(cluster_group.clone(), Vec::new(), &mut access)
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
        let cf_entities: Vec<(Uuid, serde_json::Value)> = created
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
        match masked_custom_fields_page(&state, CLUSTER_GROUP_CONTENT_TYPE, cf_entities).await {
            Ok(masked) => {
                for (item, view) in created.iter_mut().zip(masked) {
                    item.custom_fields = Some(view);
                }
            }
            Err(error) => return handle_app_error(error),
        }
    }

    (StatusCode::OK, Json(BulkCreateResponse { created, errors })).into_response()
}

/// Update a cluster type.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/cluster_groups/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Cluster type id"),
    ),
    request_body = ClusterGroupPayload,
    responses(
        (status = 200, description = "Cluster type updated", body = ClusterGroup),
        (status = 404, description = "Cluster type not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Cluster type update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Cluster type update failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_cluster_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<ClusterGroupPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let cluster_group_id = match parse_uuid(&id, "cluster_group_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let name = match parse_required_string(&payload.name, "name") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let slug = match parse_required_string(&payload.slug, "slug") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let service = state.services.inventory_admin.clone();

    let cluster_group = ClusterGroup {
        id: cluster_group_id,
        external_id: None,
        name,
        slug,
        description: payload.description,
        piping_synced_at: None,
        ..Default::default()
    };

    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        &state,
        &request_context,
    );
    match service
        .update_cluster_group(cluster_group.clone(), Vec::new(), &mut access)
        .await
    {
        Ok(mut stored) => {
            let raw = stored
                .custom_fields
                .clone()
                .unwrap_or(serde_json::Value::Null);
            match masked_custom_fields(&state, CLUSTER_GROUP_CONTENT_TYPE, stored.id, &raw).await {
                Ok(view) => stored.custom_fields = Some(view),
                Err(error) => return handle_app_error(error),
            }
            bump_host_config_cache_generation(&state).await;
            (StatusCode::OK, Json(stored)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Delete a cluster type.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/cluster_groups/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Cluster type id"),
    ),
    responses(
        (status = 204, description = "Cluster type deleted"),
        (status = 404, description = "Cluster type not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Cluster type delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Cluster type delete failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_cluster_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let cluster_group_id = match parse_uuid(&id, "cluster_group_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let service = state.services.inventory_admin.clone();
    let mut access = crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(
        &state,
        &request_context,
    );
    match service
        .delete_cluster_group(cluster_group_id, &mut access)
        .await
    {
        Ok(()) => {
            bump_host_config_cache_generation(&state).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &request_context, error).await)
        }
    }
}
