use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use uuid::Uuid;

use super::super::list_fields::prepare_inventory_ordering;
use super::super::mutation_access::MutationAccess;
use super::super::{
    InventoryListEnvelope, masked_custom_fields, masked_custom_fields_page, parse_required_string,
    parse_uuid, validate_and_split_custom_fields,
};
use crate::api::connection_target_visibility::{
    InventoryReadPolicyContext, InventoryReadVisibility, resolve_inventory_read_context,
};
use crate::api::middleware::{auth::AuthContext, error::handle_app_error, request_id::RequestId};
use crate::api::rest::{
    envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated},
    request_context::build_request_context,
};
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::domain::dcim::site::SiteType;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::site_repository::SITE_TYPE_COLUMNS;
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

const CONTENT_TYPE: &str = "dcim.sitetype";

fn read_predicate(decision: InventoryReadVisibility) -> Result<VisibilityPredicate, AppError> {
    match decision {
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
    }
}

/// The typed Inventory row scope of one Site Type read. `dcim.sitetype` is a
/// registered coarse public type, so the facets come from the registry — today no
/// key is declared — and the predicate carries the identity and the
/// discriminator only.
fn site_type_read_predicate(
    policy_context: &InventoryReadPolicyContext,
) -> Result<VisibilityPredicate, AppError> {
    let facets: Vec<Facet> = content_type::inventory_type_attribute_keys(CONTENT_TYPE)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect();
    read_predicate(policy_context.compile(CONTENT_TYPE, &facets)?)
}

#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct SiteTypeListQuery {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub search: Option<String>,
    pub ordering: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct SiteTypePayload {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub description: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

async fn mask(state: &AppState, mut item: SiteType) -> Result<SiteType, AppError> {
    item.custom_fields =
        masked_custom_fields(state, CONTENT_TYPE, item.id, &item.custom_fields).await?;
    Ok(item)
}

#[utoipa::path(get, path = "/api/v1/inventory/site_types", tag = "inventory", params(SiteTypeListQuery), responses((status = 200, description = "The site types visible to the caller", body = InventoryListEnvelope<SiteType>)))]
pub async fn list_site_types(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<SiteTypeListQuery>,
) -> Response {
    let ctx = build_request_context(&request_id, auth, &headers);
    let read_context = match resolve_inventory_read_context(&state, &ctx).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match site_type_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let ordering = match prepare_inventory_ordering(
        &state,
        &ctx,
        CONTENT_TYPE,
        query.ordering.as_deref(),
        SITE_TYPE_COLUMNS,
    )
    .await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let limit = clamp_limit(query.limit);
    let offset = clamp_offset(query.offset);
    let search = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (mut items, total) = match state
        .repositories
        .sites
        .list_site_types(
            i64::from(limit),
            i64::from(offset),
            search,
            &ordering,
            &visibility,
        )
        .await
    {
        Ok(value) => value,
        Err(e) => return handle_app_error(e),
    };
    let values = items
        .iter()
        .map(|item| (item.id, item.custom_fields.clone()))
        .collect();
    let masked = match masked_custom_fields_page(&state, CONTENT_TYPE, values).await {
        Ok(value) => value,
        Err(e) => return handle_app_error(e),
    };
    for (item, value) in items.iter_mut().zip(masked) {
        item.custom_fields = value;
    }
    (
        StatusCode::OK,
        Json(InventoryListEnvelope {
            items,
            total,
            limit,
            offset,
        }),
    )
        .into_response()
}

#[utoipa::path(get, path = "/api/v1/inventory/site_types/{id}", tag = "inventory", params(("id" = String, Path)), responses((status = 200, description = "One site type", body = SiteType)))]
pub async fn get_site_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let ctx = build_request_context(&request_id, auth, &headers);
    let read_context = match resolve_inventory_read_context(&state, &ctx).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match site_type_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "site_type_id") {
        Ok(id) => id,
        Err(e) => return handle_app_error(e),
    };
    match state
        .repositories
        .sites
        .get_visible_site_type(id, &visibility)
        .await
    {
        Ok(Some(item)) => match mask(&state, item).await {
            Ok(item) => Json(item).into_response(),
            Err(e) => handle_app_error(e),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Site type not found".into())),
        Err(e) => handle_app_error(e),
    }
}

async fn save(
    state: &AppState,
    ctx: &RequestContext,
    id: Option<Uuid>,
    payload: SiteTypePayload,
) -> Result<SiteType, AppError> {
    let create = id.is_none();
    let existing = match id {
        Some(id) => Some(
            state
                .repositories
                .sites
                .load_site_type(id)
                .await?
                .ok_or_else(|| AppError::NotFound("Site type not found".into()))?,
        ),
        None => None,
    };
    let name = payload
        .name
        .or_else(|| existing.as_ref().map(|x| x.name.clone()))
        .ok_or_else(|| AppError::Validation("name is required".into()))?;
    let slug = payload
        .slug
        .or_else(|| existing.as_ref().map(|x| x.slug.clone()))
        .ok_or_else(|| AppError::Validation("slug is required".into()))?;
    let outcome =
        validate_and_split_custom_fields(state, CONTENT_TYPE, payload.custom_fields, create)
            .await?;
    let custom_fields = outcome
        .as_ref()
        .map(|x| x.custom_field_data.clone())
        .or_else(|| existing.as_ref().map(|x| x.custom_fields.clone()))
        .unwrap_or_else(|| serde_json::json!({}));
    let item = SiteType {
        id: id.unwrap_or_else(Uuid::now_v7),
        name: parse_required_string(&name, "name")?,
        slug: parse_required_string(&slug, "slug")?,
        description: payload
            .description
            .or_else(|| existing.map(|x| x.description))
            .unwrap_or_default(),
        custom_fields,
    };
    let intents = state.services.custom_field_values.prepare_secret_intents(
        item.id,
        outcome.map(|x| x.secret_intents).unwrap_or_default(),
    )?;
    let stored = state
        .repositories
        .sites
        .save_site_type(&item, create, intents, &mut MutationAccess::new(state, ctx))
        .await?;
    mask(state, stored).await
}

#[utoipa::path(post, path = "/api/v1/inventory/site_types", tag = "inventory", request_body = SiteTypePayload, responses((status = 201, description = "The created site type", body = SiteType)))]
pub async fn create_site_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<SiteTypePayload>,
) -> Response {
    let ctx = build_request_context(&request_id, Some(auth), &headers);
    match save(&state, &ctx, None, payload).await {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(e) => handle_app_error(e),
    }
}

#[utoipa::path(put, path = "/api/v1/inventory/site_types/{id}", tag = "inventory", params(("id" = String, Path)), request_body = SiteTypePayload, responses((status = 200, description = "The updated site type", body = SiteType)))]
pub async fn update_site_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<SiteTypePayload>,
) -> Response {
    let ctx = build_request_context(&request_id, Some(auth), &headers);
    let id = match parse_uuid(&id, "site_type_id") {
        Ok(id) => id,
        Err(e) => return handle_app_error(e),
    };
    match save(&state, &ctx, Some(id), payload).await {
        Ok(item) => Json(item).into_response(),
        Err(e) => handle_app_error(e),
    }
}

#[utoipa::path(delete, path = "/api/v1/inventory/site_types/{id}", tag = "inventory", params(("id" = String, Path)), responses((status = 204, description = "The site type was deleted")))]
pub async fn delete_site_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let ctx = build_request_context(&request_id, Some(auth), &headers);
    let id = match parse_uuid(&id, "site_type_id") {
        Ok(id) => id,
        Err(e) => return handle_app_error(e),
    };
    match state
        .repositories
        .sites
        .delete_site_type(id, &mut MutationAccess::new(&state, &ctx))
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => handle_app_error(AppError::NotFound("Site type not found".into())),
        Err(e) => handle_app_error(e),
    }
}
