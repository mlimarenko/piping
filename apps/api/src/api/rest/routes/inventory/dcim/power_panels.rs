use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    InventoryReadPolicyContext, InventoryReadVisibility, resolve_inventory_read_context,
};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::inventory::domain::PowerPanel;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::power_panel_repository::{
    POWER_PANEL_COLUMNS, POWER_PANEL_CONTENT_TYPE, PowerPanelFilter, PowerPanelRepository,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_uuids};
use piping_inventory_domain::errors::AppError;

use super::super::{
    BulkCreateRequest, BulkCreateResponse, InventoryListEnvelope,
    bump_host_config_cache_generation, parse_optional_uuid, parse_required_string, parse_uuid,
    push_bulk_error, require_bulk_items,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};

super::super::impl_inventory_custom_fields!(PowerPanel, "dcim.powerpanel");

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct PowerPanelListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub site_id: Option<String>,
    pub location_id: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct PowerPanelPayload {
    pub name: String,
    pub site_id: String,
    pub location_id: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

struct ParsedPowerPanel {
    name: String,
    site_id: Uuid,
    location_id: Option<Uuid>,
}

fn parse_power_panel_payload(payload: &PowerPanelPayload) -> Result<ParsedPowerPanel, AppError> {
    Ok(ParsedPowerPanel {
        name: parse_required_string(&payload.name, "name")?,
        site_id: parse_uuid(&payload.site_id, "site_id")?,
        location_id: parse_optional_uuid(payload.location_id.clone(), "location_id")?,
    })
}

fn build_power_panel(id: Uuid, parsed: ParsedPowerPanel, payload: PowerPanelPayload) -> PowerPanel {
    PowerPanel {
        id,
        name: parsed.name,
        site_id: parsed.site_id,
        location_id: parsed.location_id,
        description: payload.description.unwrap_or_default(),
        comments: payload.comments.unwrap_or_default(),
        ..Default::default()
    }
}

fn read_predicate(decision: InventoryReadVisibility) -> Result<VisibilityPredicate, AppError> {
    match decision {
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
    }
}

/// The typed Inventory row scope of one power-panel read. The class is coarse, so
/// only the identity and the `dcim.powerpanel` discriminator are representable.
fn power_panel_read_predicate(
    policy_context: &InventoryReadPolicyContext,
) -> Result<VisibilityPredicate, AppError> {
    read_predicate(policy_context.compile(POWER_PANEL_CONTENT_TYPE, &[])?)
}

/// List power panels.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/power-panels",
    operation_id = "list_inventory_power_panels",
    tag = "inventory",
    params(PowerPanelListQuery),
    responses(
        (status = 200, description = "Power panels", body = InventoryListEnvelope<PowerPanel>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_power_panels(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<PowerPanelListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let read_context = match resolve_inventory_read_context(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match power_panel_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        POWER_PANEL_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let site_id = match parse_csv_uuids(query.site_id.as_deref(), "site_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let location_id = match parse_csv_uuids(query.location_id.as_deref(), "location_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .power_panels
        .list(
            PowerPanelFilter {
                search: piping_inventory_domain::shared::list_query::search_pattern(
                    query.search.as_deref(),
                ),
                site_id,
                location_id,
                sort,
                visibility: (!visibility.is_always()).then_some(visibility),
            },
            query.limit,
            query.offset,
        )
        .await
    {
        Ok((mut items, total)) => {
            // The response carries the canonical masked custom-field view of the
            // readable page; the stored document and secret bindings are untouched.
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

/// Get a power panel.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/power-panels/{id}",
    operation_id = "get_inventory_power_panel",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Power panel ID"),
    ),
    responses(
        (status = 200, description = "Power panel", body = PowerPanel),
        (status = 404, description = "Power panel not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_power_panel(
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
    let visibility = match power_panel_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let entity_id = match parse_uuid(&id, "power_panel_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .power_panels
        .get_visible_by_id(entity_id, &visibility)
        .await
    {
        Ok(Some(item)) => {
            super::super::masked_inventory_response(&state, StatusCode::OK, item).await
        }
        Ok(None) => handle_app_error(AppError::NotFound("Power panel not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a power panel.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/power-panels",
    operation_id = "create_inventory_power_panel",
    tag = "inventory",
    request_body = PowerPanelPayload,
    responses(
        (status = 201, description = "Power panel created", body = PowerPanel),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_power_panel(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<PowerPanelPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let parsed = match parse_power_panel_payload(&payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let item = build_power_panel(Uuid::now_v7(), parsed, payload);
    match state
        .repositories
        .power_panels
        .create(&item, &mut MutationAccess::new(&state, &request_context))
        .await
    {
        Ok(record) => {
            bump_host_config_cache_generation(&state).await;
            super::super::masked_inventory_response(&state, StatusCode::CREATED, record).await
        }
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create power panels.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/power-panels/bulk",
    operation_id = "bulk_create_inventory_power_panels",
    tag = "inventory",
    request_body = BulkCreateRequest<PowerPanelPayload>,
    responses(
        (status = 200, description = "Bulk power panel create result", body = BulkCreateResponse<PowerPanel>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_power_panels(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<PowerPanelPayload>>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };

    let mut created = Vec::new();
    let mut errors = Vec::new();

    // Each item is its own write transaction, so one refused or failing item does
    // not roll back another and no echo outlives its transaction.
    for (index, payload) in items.into_iter().enumerate() {
        let parsed = match parse_power_panel_payload(&payload) {
            Ok(value) => value,
            Err(error) => {
                push_bulk_error(&mut errors, index, error);
                continue;
            }
        };
        let item = build_power_panel(Uuid::now_v7(), parsed, payload);

        match state
            .repositories
            .power_panels
            .create(&item, &mut MutationAccess::new(&state, &request_context))
            .await
        {
            Ok(record) => created.push(record),
            Err(error) => push_bulk_error(&mut errors, index, error),
        }
    }

    if !created.is_empty() {
        bump_host_config_cache_generation(&state).await;
    }

    // One masked projection for the whole created page, through the same owner as
    // list and detail; the stored documents and secret bindings are untouched.
    if let Err(error) = super::super::mask_inventory_projection_page(&state, &mut created).await {
        return handle_app_error(error);
    }

    (StatusCode::OK, Json(BulkCreateResponse { created, errors })).into_response()
}

/// Update a power panel.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/power-panels/{id}",
    operation_id = "update_inventory_power_panel",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Power panel ID"),
    ),
    request_body = PowerPanelPayload,
    responses(
        (status = 200, description = "Power panel updated", body = PowerPanel),
        (status = 404, description = "Power panel not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_power_panel(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<PowerPanelPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let entity_id = match parse_uuid(&id, "power_panel_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let parsed = match parse_power_panel_payload(&payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let item = build_power_panel(entity_id, parsed, payload);
    match state
        .repositories
        .power_panels
        .update(&item, &mut MutationAccess::new(&state, &request_context))
        .await
    {
        Ok(Some(record)) => {
            bump_host_config_cache_generation(&state).await;
            super::super::masked_inventory_response(&state, StatusCode::OK, record).await
        }
        Ok(None) => handle_app_error(AppError::NotFound("Power panel not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a power panel.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/power-panels/{id}",
    operation_id = "delete_inventory_power_panel",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Power panel ID"),
    ),
    responses(
        (status = 204, description = "Power panel deleted"),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_power_panel(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let entity_id = match parse_uuid(&id, "power_panel_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .power_panels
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
        Ok(false) => handle_app_error(AppError::NotFound("Power panel not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}
