//! Source-bound durable sync conflict read model and typed decision commands.
//!
//! Every read and command names the transport it is scoped to. The durable
//! domain is loaded from that stored source, never taken from the request, and
//! the local object is resolved through the same typed Inventory read gate as
//! inventory detail before any evidence value or count is projected.

use std::collections::HashMap;

use axum::{Extension, Json, extract::State, http::HeaderMap, response::IntoResponse};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::api::event_object_visibility::EventObjectVisibility;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::sources::{
    ensure_access as ensure_provider_collection_access, ensure_source_resource,
};
use crate::app::AppState;
use crate::contexts::sync::application::conflict_resolution::{
    Ceilings, ConflictDetail, ConflictObjectLink, ConflictSummary, Decision, DecisionAuthority,
    DecisionReceipt, DecisionRequest, LiveConflictService, Preview,
};
use crate::contexts::sync::domain::{InventoryEntity, Provider};
use crate::contexts::sync::infrastructure::persistence::local_inventory_target::bound_object_attributes;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::request_context::RequestContext;

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ConflictListQuery {
    /// Transport identity of the source the list is scoped to.
    pub provider_id: Uuid,
    pub resolved: Option<bool>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ConflictScopeQuery {
    /// Transport identity of the source the addressed conflict belongs to.
    pub provider_id: Uuid,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ConflictObjectLinkQuery {
    /// Canonical native content type, for example `dcim.site`.
    pub object_type: String,
    pub object_id: Uuid,
}

/// Use the persisted domain for policy evaluation without returning a source
/// or revealing its absence before the addressed Read check.
async fn load_source(
    state: &AppState,
    request_context: &RequestContext,
    provider_id: Uuid,
) -> Result<Provider, AppError> {
    let provider = state
        .services
        .source_service
        .get_source(provider_id)
        .await?;
    let domain_id = provider.as_ref().map(|source| source.domain_id);
    ensure_source_resource(state, request_context, provider_id, Action::Read, domain_id).await?;
    provider.ok_or_else(|| AppError::NotFound("Provider not found".into()))
}

/// The visibility registry names a canonical content type (`dcim.site`), while
/// a stored conflict names the source entity (`dcim.sites`). Resolve the one
/// into the other through the closed inventory catalogue and require the
/// persisted binding to name that same target type.
fn visibility_object_type(source_entity: &str, target_entity: &str) -> Option<String> {
    let entity = InventoryEntity::from_source_key(source_entity)?;
    if entity.target_key() != target_entity {
        return None;
    }
    let (app_label, model) = entity.content_type()?;
    Some(format!("{app_label}.{model}"))
}

async fn object_visible(
    gate: &mut EventObjectVisibility,
    state: &AppState,
    source_entity: &str,
    target_entity: &str,
    local_id: Uuid,
) -> Result<bool, AppError> {
    let Some(object_type) = visibility_object_type(source_entity, target_entity) else {
        return Ok(false);
    };
    gate.allows_current_object(state, &object_type, local_id)
        .await
}

/// The caller must hold an Inventory read grant; the object-level predicate is
/// applied per candidate through [`object_visible`].
async fn read_gate(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<EventObjectVisibility, AppError> {
    let gate = EventObjectVisibility::for_request(state, request_context).await?;
    if !gate.has_read_grant() {
        return Err(AppError::Forbidden(
            "sync_conflict:inventory_read_required".into(),
        ));
    }
    Ok(gate)
}

type ObjectAttributes = HashMap<String, Value>;

/// Typed attributes of the exact local object, from the canonical loader.
///
/// The transaction exists only to resolve the row and is rolled back; no writer
/// lock is taken. An absent object or an unresolvable projection yields `None`,
/// which keeps every write action closed.
async fn object_attributes(
    state: &AppState,
    domain_id: Uuid,
    source_entity: &str,
    local_id: Uuid,
) -> Result<Option<ObjectAttributes>, AppError> {
    let Some(entity) = InventoryEntity::from_source_key(source_entity) else {
        return Ok(None);
    };
    let mut transaction = state.db_pool.begin().await?;
    let attributes = bound_object_attributes(&mut transaction, entity, local_id, domain_id).await?;
    transaction.rollback().await?;
    Ok(attributes.and_then(|value| match value {
        Value::Object(map) => Some(map.into_iter().collect()),
        _ => None,
    }))
}

/// One action against the exact object with its resolved attributes.
///
/// Missing attributes are a refusal, never a fallback to the attribute-blind
/// collection check.
async fn ensure_object_action(
    state: &AppState,
    request_context: &RequestContext,
    local_id: Uuid,
    action: Action,
    attributes: Option<&ObjectAttributes>,
) -> Result<(), AppError> {
    let Some(attributes) = attributes else {
        return Err(AppError::Forbidden(
            "sync_conflict:object_attributes_unavailable".into(),
        ));
    };
    let resource = format!("inventory:{local_id}");
    state
        .services
        .policy_evaluation
        .ensure_access_with_attributes(
            request_context,
            action,
            ResourceType::Inventory,
            Some(&resource),
            Some(attributes.clone()),
        )
        .await
}

/// The effective command ceilings of this request for one concrete object.
///
/// Read was already proved by the typed visibility gate; update and delete are
/// object-scoped AND attribute-scoped, so a collection grant or an attribute-
/// blind check cannot open a command.
async fn object_ceilings(
    state: &AppState,
    request_context: &RequestContext,
    domain_id: Uuid,
    source_entity: &str,
    local_id: Uuid,
) -> Result<(Ceilings, Option<ObjectAttributes>), AppError> {
    let attributes = object_attributes(state, domain_id, source_entity, local_id).await?;
    // The writer's independent admission is Execute x Inventory; mirror it so
    // preview never offers a command the writer will refuse.
    let execute = state
        .services
        .policy_evaluation
        .ensure_access(
            request_context,
            Action::Execute,
            ResourceType::Inventory,
            None,
        )
        .await
        .is_ok();
    let write = execute
        && ensure_object_action(
            state,
            request_context,
            local_id,
            Action::Update,
            attributes.as_ref(),
        )
        .await
        .is_ok();
    let delete = execute
        && ensure_object_action(
            state,
            request_context,
            local_id,
            Action::Delete,
            attributes.as_ref(),
        )
        .await
        .is_ok();
    Ok((Ceilings::new(true, write, delete), attributes))
}

/// Admission for one typed decision against the exact object, evaluated afresh
/// on every request including a repeated command.
async fn require_object_decision(
    state: &AppState,
    request_context: &RequestContext,
    local_id: Uuid,
    decision: Decision,
    attributes: Option<&ObjectAttributes>,
) -> Result<(), AppError> {
    let (primary, secondary) = decision.actions();
    ensure_object_action(state, request_context, local_id, primary, attributes).await?;
    if let Some(secondary) = secondary {
        ensure_object_action(state, request_context, local_id, secondary, attributes).await?;
    }
    Ok(())
}

#[utoipa::path(
    get,
    path = "/api/v1/sync/conflicts",
    tag = "sync-conflicts",
    summary = "List durable sync conflicts of one source",
    params(ConflictListQuery),
    responses(
        (status = 200, description = "Success", body = Vec<ConflictSummary>),
        (status = 400, description = "Invalid request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Forbidden", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn list_conflicts(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<ConflictListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let provider = match load_source(&state, &request_context, query.provider_id).await {
        Ok(provider) => provider,
        Err(error) => return handle_app_error(error),
    };
    let mut gate = match read_gate(&state, &request_context).await {
        Ok(gate) => gate,
        Err(error) => return handle_app_error(error),
    };
    let service = LiveConflictService::new(state.db_pool.clone());
    let candidates = match service.candidates(provider.domain_id, query.resolved).await {
        Ok(candidates) => candidates,
        Err(error) => return handle_app_error(error),
    };
    // Filter before projecting a summary or applying pagination. An object the
    // request cannot prove stays out of the page and out of any count.
    let mut visible = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        match object_visible(
            &mut gate,
            &state,
            &candidate.source_entity,
            &candidate.target_entity,
            candidate.local_id,
        )
        .await
        {
            Ok(true) => visible.push(candidate.id),
            Ok(false) => {}
            Err(error) => return handle_app_error(error),
        }
    }
    let offset = usize::try_from(query.offset.unwrap_or(0).max(0)).unwrap_or(0);
    let limit = usize::try_from(query.limit.unwrap_or(50).clamp(1, 200)).unwrap_or(50);
    let page: Vec<Uuid> = visible.into_iter().skip(offset).take(limit).collect();
    match service.summaries(&page).await {
        Ok(mut conflicts) => {
            // The response names the addressed transport, never a provider
            // picked from the domain by display order.
            for conflict in &mut conflicts {
                conflict.provider_name = provider.name.clone();
            }
            Json(conflicts).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/sync/conflicts/object-link",
    tag = "sync-conflicts",
    summary = "Read a reachable discrepancy link for one native object",
    params(ConflictObjectLinkQuery),
    responses(
        (status = 200, description = "Reachable recorded discrepancy", body = ConflictObjectLink),
        (status = 400, description = "Invalid request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "No link can be provided for this request", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn get_conflict_object_link(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<ConflictObjectLinkQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    match resolve_object_link(&state, &request_context, &query).await {
        Ok(link) => Json(link).into_response(),
        Err(error) => handle_app_error(match error {
            AppError::Forbidden(_) | AppError::NotFound(_) => object_link_unavailable(),
            other => other,
        }),
    }
}

fn object_link_unavailable() -> AppError {
    AppError::NotFound("Discrepancy link unavailable".into())
}

async fn ensure_link_object_visible(
    state: &AppState,
    request_context: &RequestContext,
    query: &ConflictObjectLinkQuery,
) -> Result<(), AppError> {
    let mut gate = read_gate(state, request_context).await?;
    if !gate
        .allows_current_object(state, &query.object_type, query.object_id)
        .await?
    {
        return Err(object_link_unavailable());
    }
    Ok(())
}

async fn resolve_object_link(
    state: &AppState,
    request_context: &RequestContext,
    query: &ConflictObjectLinkQuery,
) -> Result<ConflictObjectLink, AppError> {
    let entity = InventoryEntity::from_content_type_token(&query.object_type)
        .ok_or_else(object_link_unavailable)?;
    ensure_link_object_visible(state, request_context, query).await?;

    let service = LiveConflictService::new(state.db_pool.clone());
    let link = service
        .object_link(entity, query.object_id)
        .await?
        .ok_or_else(object_link_unavailable)?;

    // The destination first loads provider metadata under the collection gate,
    // then reads the conflict under the recorded transport's addressed policy.
    ensure_provider_collection_access(state, request_context, Action::Read).await?;
    let source = load_source(state, request_context, link.provider_id).await?;
    if !source.is_enabled {
        return Err(object_link_unavailable());
    }
    ensure_link_object_visible(state, request_context, query).await?;
    if service.object_link(entity, query.object_id).await? != Some(link) {
        return Err(object_link_unavailable());
    }
    Ok(link)
}

#[utoipa::path(
    get,
    path = "/api/v1/sync/conflicts/{id}",
    tag = "sync-conflicts",
    summary = "Read one durable sync conflict of one source",
    params(ConflictScopeQuery, ("id" = String, Path)),
    responses(
        (status = 200, description = "Success", body = ConflictDetail),
        (status = 400, description = "Invalid request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Forbidden", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 409, description = "Decision refused or stale", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn get_conflict(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<ConflictScopeQuery>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let provider = match load_source(&state, &request_context, query.provider_id).await {
        Ok(provider) => provider,
        Err(error) => return handle_app_error(error),
    };
    let Ok(id) = Uuid::parse_str(&id) else {
        return handle_app_error(AppError::Validation("invalid conflict id".into()));
    };
    let mut gate = match read_gate(&state, &request_context).await {
        Ok(gate) => gate,
        Err(error) => return handle_app_error(error),
    };
    let service = LiveConflictService::new(state.db_pool.clone());
    let scope = match service.conflict_scope(id, provider.domain_id).await {
        Ok(Some(scope)) => scope,
        Ok(None) => return handle_app_error(AppError::NotFound("Sync conflict not found".into())),
        Err(error) => return handle_app_error(error),
    };
    match object_visible(
        &mut gate,
        &state,
        &scope.source_entity,
        &scope.target_entity,
        scope.local_id,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return handle_app_error(AppError::NotFound("Sync conflict not found".into())),
        Err(error) => return handle_app_error(error),
    }
    let (ceilings, _) = match object_ceilings(
        &state,
        &request_context,
        scope.domain_id,
        &scope.source_entity,
        scope.local_id,
    )
    .await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let actor_id = request_context.user_id;
    match service.detail(id, ceilings, actor_id).await {
        Ok(mut detail) => {
            detail.conflict.provider_name = provider.name.clone();
            Json(detail).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/sync/conflicts/{id}/preview",
    tag = "sync-conflicts",
    summary = "Preview allowed conflict decisions for one source",
    params(ConflictScopeQuery, ("id" = String, Path)),
    responses(
        (status = 200, description = "Success", body = Preview),
        (status = 400, description = "Invalid request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Forbidden", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 409, description = "Decision refused or stale", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn preview_conflict(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<ConflictScopeQuery>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let provider = match load_source(&state, &request_context, query.provider_id).await {
        Ok(provider) => provider,
        Err(error) => return handle_app_error(error),
    };
    let Ok(id) = Uuid::parse_str(&id) else {
        return handle_app_error(AppError::Validation("invalid conflict id".into()));
    };
    let mut gate = match read_gate(&state, &request_context).await {
        Ok(gate) => gate,
        Err(error) => return handle_app_error(error),
    };
    let service = LiveConflictService::new(state.db_pool.clone());
    let scope = match service.conflict_scope(id, provider.domain_id).await {
        Ok(Some(scope)) => scope,
        Ok(None) => return handle_app_error(AppError::NotFound("Sync conflict not found".into())),
        Err(error) => return handle_app_error(error),
    };
    match object_visible(
        &mut gate,
        &state,
        &scope.source_entity,
        &scope.target_entity,
        scope.local_id,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return handle_app_error(AppError::NotFound("Sync conflict not found".into())),
        Err(error) => return handle_app_error(error),
    }
    let (ceilings, _) = match object_ceilings(
        &state,
        &request_context,
        scope.domain_id,
        &scope.source_entity,
        scope.local_id,
    )
    .await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let actor_id = request_context.user_id;
    match service.preview(id, ceilings, actor_id).await {
        Ok(preview) => Json(preview).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/sync/conflicts/{id}/decisions",
    tag = "sync-conflicts",
    summary = "Apply a typed conflict decision for one source",
    request_body = DecisionRequest,
    params(ConflictScopeQuery, ("id" = String, Path)),
    responses(
        (status = 200, description = "Success", body = DecisionReceipt),
        (status = 400, description = "Invalid request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Forbidden", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 409, description = "Decision refused or stale", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn decide_conflict(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<ConflictScopeQuery>,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<DecisionRequest>,
) -> impl IntoResponse {
    let actor_kind = if auth_context.api_token_id.is_some() {
        "api_token"
    } else if auth_context.user_id.is_some() {
        "user"
    } else {
        "system"
    }
    .to_string();
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let provider = match load_source(&state, &request_context, query.provider_id).await {
        Ok(provider) => provider,
        Err(error) => return handle_app_error(error),
    };
    let Ok(id) = Uuid::parse_str(&id) else {
        return handle_app_error(AppError::Validation("invalid conflict id".into()));
    };
    let mut gate = match read_gate(&state, &request_context).await {
        Ok(gate) => gate,
        Err(error) => return handle_app_error(error),
    };
    let service = LiveConflictService::new(state.db_pool.clone());
    let decision_scope = match service
        .decision_scope(id, provider.domain_id, &payload)
        .await
    {
        Ok(Some(value)) => value,
        Ok(None) => return handle_app_error(AppError::NotFound("Sync conflict not found".into())),
        Err(error) => return handle_app_error(error),
    };
    let scope = decision_scope.object;
    match object_visible(
        &mut gate,
        &state,
        &scope.source_entity,
        &scope.target_entity,
        scope.local_id,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return handle_app_error(AppError::NotFound("Sync conflict not found".into())),
        Err(error) => return handle_app_error(error),
    }
    // Every command, including a replay of a stored receipt, names the exact
    // object and evaluates the request's live action rights against it with the
    // resolved typed attributes. Missing attributes stay a refusal.
    let (ceilings, attributes) = match object_ceilings(
        &state,
        &request_context,
        scope.domain_id,
        &scope.source_entity,
        scope.local_id,
    )
    .await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = state
        .services
        .policy_evaluation
        .ensure_access(
            &request_context,
            Action::Execute,
            ResourceType::Inventory,
            None,
        )
        .await
    {
        return handle_app_error(error);
    }
    if let Err(error) = require_object_decision(
        &state,
        &request_context,
        scope.local_id,
        payload.decision,
        attributes.as_ref(),
    )
    .await
    {
        return handle_app_error(error);
    }
    if let Some(receipt) = decision_scope.retired_unlink_receipt {
        return Json(receipt).into_response();
    }
    let actor_id = request_context.user_id;
    // The route's request snapshot only admits the call; the writer re-resolves
    // this principal against durable state at its own boundaries.
    let authority = DecisionAuthority::from_request(
        state.services.principal_authority.clone(),
        request_context,
    );
    match service
        .decide(
            state.redis.clone(),
            authority,
            id,
            &payload,
            ceilings,
            actor_id,
            &actor_kind,
        )
        .await
    {
        Ok(receipt) => Json(receipt).into_response(),
        Err(error) => handle_app_error(error),
    }
}
