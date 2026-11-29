//! Service templates REST routes — CRUD + bulk (IPAM > Service templates).
//!
//! Reads apply the caller's typed `ipam.servicetemplate` row predicate; writes
//! are decided by the canonical mutation authorizer inside the repository
//! transaction. The rows carry no references, so a write decides only its own
//! object identity.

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
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::inventory::domain::ServiceTemplate;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::domain::ipam::service::validate_port_mappings;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::ipam::service_template_repository::SERVICE_TEMPLATE_CONTENT_TYPE;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    SERVICE_TEMPLATE_COLUMNS, ServiceTemplateFilter, ServiceTemplateRepository,
};
use piping_inventory_domain::shared::list_query::SortSpec;
use piping_inventory_domain::errors::AppError;

use super::super::mutation_access::MutationAccess;
use super::super::{
    BulkCreateRequest, BulkCreateResponse, InventoryListEnvelope,
    bump_host_config_cache_generation, parse_required_string, parse_uuid, push_bulk_error,
    require_bulk_items,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ServiceTemplateListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ServiceTemplatePayload {
    pub name: String,
    #[schema(min_items = 1)]
    pub port_mappings: Vec<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

struct ParsedServiceTemplate {
    name: String,
    port_mappings: Vec<String>,
}

fn parse_service_template_payload(
    payload: &ServiceTemplatePayload,
) -> Result<ParsedServiceTemplate, AppError> {
    Ok(ParsedServiceTemplate {
        name: parse_required_string(&payload.name, "name")?,
        port_mappings: validate_port_mappings(&payload.port_mappings)?,
    })
}

fn build_service_template(
    id: Uuid,
    parsed: ParsedServiceTemplate,
    payload: ServiceTemplatePayload,
) -> ServiceTemplate {
    ServiceTemplate {
        id,
        name: parsed.name,
        port_mappings: parsed.port_mappings,
        description: payload.description.unwrap_or_default(),
        comments: payload.comments.unwrap_or_default(),
        ..Default::default()
    }
}

/// The facets a service template's declared projection exposes, derived from the
/// canonical content-type registry.
fn declared_service_template_facets() -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(SERVICE_TEMPLATE_CONTENT_TYPE)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed `Read × Inventory` row scope of one service-template read. No
/// applicable read grant is refused; a hidden row reads as missing.
async fn service_template_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<VisibilityPredicate, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    match policy_context.compile(
        SERVICE_TEMPLATE_CONTENT_TYPE,
        &declared_service_template_facets(),
    )? {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
    }
}

/// List service templates.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/service-templates",
    operation_id = "list_inventory_service_templates",
    tag = "inventory",
    params(ServiceTemplateListQuery),
    responses(
        (status = 200, description = "Service templates", body = InventoryListEnvelope<ServiceTemplate>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_service_templates(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ServiceTemplateListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match service_template_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        SERVICE_TEMPLATE_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let filter = ServiceTemplateFilter {
        search: piping_inventory_domain::shared::list_query::search_pattern(
            query.search.as_deref(),
        ),
        sort,
    };
    let visibility = (!visibility.is_always()).then_some(&visibility);
    match state
        .repositories
        .service_templates
        .list_paginated(query.limit, query.offset, filter, visibility)
        .await
    {
        Ok((items, total)) => (
            StatusCode::OK,
            Json(InventoryListEnvelope {
                items,
                total,
                limit: resolved_limit,
                offset: resolved_offset,
            }),
        )
            .into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Get a service template.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/service-templates/{id}",
    operation_id = "get_inventory_service_template",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Service template ID"),
    ),
    responses(
        (status = 200, description = "Service template", body = ServiceTemplate),
        (status = 404, description = "Service template not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_service_template(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match service_template_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let entity_id = match parse_uuid(&id, "service_template_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = (!visibility.is_always()).then_some(&visibility);
    match state
        .repositories
        .service_templates
        .get_by_id(entity_id, visibility)
        .await
    {
        Ok(Some(item)) => (StatusCode::OK, Json(item)).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Service template not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a service template.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/service-templates",
    operation_id = "create_inventory_service_template",
    tag = "inventory",
    request_body = ServiceTemplatePayload,
    responses(
        (status = 201, description = "Service template created", body = ServiceTemplate),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_service_template(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ServiceTemplatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let parsed = match parse_service_template_payload(&payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let item = build_service_template(Uuid::now_v7(), parsed, payload);
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .service_templates
        .create(&item, &mut access)
        .await
    {
        Ok(()) => {
            bump_host_config_cache_generation(&state).await;
            (StatusCode::CREATED, Json(item)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create service templates.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/service-templates/bulk",
    operation_id = "bulk_create_inventory_service_templates",
    tag = "inventory",
    request_body = BulkCreateRequest<ServiceTemplatePayload>,
    responses(
        (status = 200, description = "Bulk service template create result", body = BulkCreateResponse<ServiceTemplate>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_service_templates(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<ServiceTemplatePayload>>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };

    let mut created = Vec::new();
    let mut errors = Vec::new();
    let mut access = MutationAccess::new(&state, &request_context);

    for (index, payload) in items.into_iter().enumerate() {
        let parsed = match parse_service_template_payload(&payload) {
            Ok(value) => value,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        let item = build_service_template(Uuid::now_v7(), parsed, payload);

        match state
            .repositories
            .service_templates
            .create(&item, &mut access)
            .await
        {
            Ok(()) => created.push(item),
            // The established per-item envelope: every failure — including an
            // authorization refusal for this one candidate — is reported for its
            // index while the siblings keep their own outcomes.
            Err(error) => push_bulk_error(&mut errors, index, error),
        }
    }

    if !created.is_empty() {
        bump_host_config_cache_generation(&state).await;
    }

    (StatusCode::OK, Json(BulkCreateResponse { created, errors })).into_response()
}

/// Update a service template.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/service-templates/{id}",
    operation_id = "update_inventory_service_template",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Service template ID"),
    ),
    request_body = ServiceTemplatePayload,
    responses(
        (status = 200, description = "Service template updated", body = ServiceTemplate),
        (status = 404, description = "Service template not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_service_template(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<ServiceTemplatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let entity_id = match parse_uuid(&id, "service_template_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let parsed = match parse_service_template_payload(&payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let item = build_service_template(entity_id, parsed, payload);
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .service_templates
        .update(&item, &mut access)
        .await
    {
        Ok(true) => {
            bump_host_config_cache_generation(&state).await;
            (StatusCode::OK, Json(item)).into_response()
        }
        Ok(false) => handle_app_error(AppError::NotFound("Service template not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a service template.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/service-templates/{id}",
    operation_id = "delete_inventory_service_template",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Service template ID"),
    ),
    responses(
        (status = 204, description = "Service template deleted"),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_service_template(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let entity_id = match parse_uuid(&id, "service_template_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .service_templates
        .delete(entity_id, &mut access)
        .await
    {
        Ok(true) => {
            bump_host_config_cache_generation(&state).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => handle_app_error(AppError::NotFound("Service template not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}
