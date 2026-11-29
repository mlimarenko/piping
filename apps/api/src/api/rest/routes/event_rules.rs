//! Event rules (with fail-closed condition dry-run), transactional outbox read,
//! user object subscriptions, and durable in-app notifications
//! (`PIP-395`, `PIP-394`, `PIP-399`, `PIP-398`).

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

use crate::api::rest::routes::inventory::native::data_sources::validate_data_source_url;

use crate::api::event_object_visibility::EventObjectVisibility;
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::permission_helpers::ensure_access;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use crate::contexts::event_rules::{
    EventRuleCondition, EventRuleDryRunResponse, MAX_CORRELATION_DEPTH, NativeJobAction,
    RULE_WRITE_ACTIONS, evaluate_rule_conditions, validate_event_conditions,
    validate_native_conditions,
};
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};
use piping_inventory_domain::shared::request_context::RequestContext;

const ALLOWED_EVENTS: &[&str] = &["create", "update", "delete"];
const ALLOWED_ACTION_TYPES: &[&str] = &["webhook", "native_job", "notification"];

fn caller_user_id(auth: &AuthContext) -> String {
    auth.user_id
        .map(|id| id.to_string())
        .or_else(|| auth.api_token_id.clone())
        .unwrap_or_else(|| auth.auth_method.clone())
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct EventRuleEntry {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub object_types: Vec<String>,
    pub event_types: Vec<String>,
    pub conditions: Vec<EventRuleCondition>,
    pub action_type: String,
    pub action_config: Value,
    pub enabled: bool,
    pub native_job_activated_at: Option<String>,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct EventRuleListResponse {
    pub items: Vec<EventRuleEntry>,
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct EventRulePayload {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub object_types: Vec<String>,
    #[serde(default)]
    pub event_types: Option<Vec<String>>,
    #[serde(default)]
    pub conditions: Option<Vec<EventRuleCondition>>,
    #[serde(default)]
    pub action_type: Option<String>,
    #[serde(default)]
    pub action_config: Option<Value>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub expected_revision: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NativeJobActivationPayload {
    pub expected_revision: i64,
    pub enabled: bool,
    pub action_config: Option<NativeJobAction>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct EventRuleDryRunRequest {
    pub conditions: Vec<EventRuleCondition>,
    pub sample: Value,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct OutboxEventEntry {
    pub id: Uuid,
    pub event_version: i32,
    pub change_id: Uuid,
    pub object_type: String,
    pub object_id: Uuid,
    pub object_repr: String,
    pub action: String,
    pub status: String,
    pub changed_fields: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct OutboxEventListResponse {
    pub items: Vec<OutboxEventEntry>,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ObjectSubscriptionEntry {
    pub id: Uuid,
    pub object_type: String,
    pub object_id: Uuid,
    pub event_types: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ObjectSubscriptionListResponse {
    pub items: Vec<ObjectSubscriptionEntry>,
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct CreateSubscriptionPayload {
    pub object_type: String,
    pub object_id: Uuid,
    #[serde(default)]
    pub event_types: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct UserNotificationEntry {
    pub id: Uuid,
    pub event_id: Uuid,
    pub object_type: String,
    pub object_id: Uuid,
    pub object_repr: String,
    pub action: String,
    pub title: String,
    pub is_read: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct UserNotificationListResponse {
    pub items: Vec<UserNotificationEntry>,
    pub unread_count: i64,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct NotificationListQuery {
    pub unread_only: Option<bool>,
    pub limit: Option<i64>,
}

fn map_rule_row(row: &sqlx::postgres::PgRow) -> Result<EventRuleEntry, AppError> {
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
    let cond_val: Value = row.try_get("conditions")?;
    let conditions: Vec<EventRuleCondition> = serde_json::from_value(cond_val).unwrap_or_default();
    let action_type: String = row.try_get("action_type")?;
    let action_config = if action_type == "native_job" {
        let template_id: Option<Uuid> = row.try_get("native_job_template_id")?;
        let principal_id: Option<Uuid> = row.try_get("native_job_service_principal_id")?;
        match (template_id, principal_id) {
            (Some(job_template_id), Some(service_principal_id)) => {
                json!(NativeJobAction {
                    job_template_id,
                    service_principal_id
                })
            }
            _ => json!({}),
        }
    } else {
        row.try_get("action_config")?
    };
    let activated_at: Option<DateTime<Utc>> = row.try_get("native_job_activated_at")?;
    Ok(EventRuleEntry {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        object_types: row.try_get("object_types")?,
        event_types: row.try_get("event_types")?,
        conditions,
        action_type,
        action_config,
        enabled: row.try_get("enabled")?,
        native_job_activated_at: activated_at.map(|at| at.to_rfc3339()),
        revision: row.try_get("revision")?,
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

fn validate_native_rule(
    object_types: &[String],
    event_types: &[String],
    conditions: &[EventRuleCondition],
) -> Result<(), AppError> {
    if object_types.is_empty()
        || !object_types
            .iter()
            .all(|kind| EventObjectVisibility::supports(kind))
    {
        return Err(AppError::Validation(
            "Unsupported native-job inventory object type".into(),
        ));
    }
    if event_types.is_empty()
        || !event_types
            .iter()
            .all(|action| EventObjectVisibility::supports_action(action))
    {
        return Err(AppError::Validation(
            "Unsupported native-job event type".into(),
        ));
    }
    validate_native_conditions(conditions)
}

async fn authorize_native_rule_request(
    state: &AppState,
    request: &RequestContext,
    action: &NativeJobAction,
) -> Result<Uuid, AppError> {
    for permission in RULE_WRITE_ACTIONS {
        ensure_access(state, request, permission, ResourceType::Inventory).await?;
    }
    state
        .services
        .playbooks
        .authorize_event_rule_configuration(
            action.job_template_id,
            action.service_principal_id,
            request,
        )
        .await?;
    request.require_authenticated_user_id()
}

const RULE_COLUMNS: &str = "id, name, description, object_types, event_types, conditions, action_type, \
    action_config, enabled, revision, created_at, updated_at, native_job_template_id, \
    native_job_service_principal_id, native_job_activated_at";

fn validate_event_types(raw: Option<Vec<String>>) -> Result<Vec<String>, AppError> {
    let list = raw.unwrap_or_else(|| {
        vec![
            "create".to_string(),
            "update".to_string(),
            "delete".to_string(),
        ]
    });
    if list.is_empty() {
        return Err(AppError::Validation(
            "at least one event_type (create, update, delete) is required".to_string(),
        ));
    }
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let lower = item.trim().to_ascii_lowercase();
        if !ALLOWED_EVENTS.contains(&lower.as_str()) {
            return Err(AppError::Validation(
                "Invalid event type; expected create, update, or delete".into(),
            ));
        }
        if !out.contains(&lower) {
            out.push(lower);
        }
    }
    Ok(out)
}

/// List event rules.
#[utoipa::path(
    get,
    path = "/api/v1/event-rules",
    tag = "events",
    responses((status = 200, description = "Event rules listed", body = EventRuleListResponse)),
)]
pub async fn list_event_rules(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    let sql = format!("SELECT {RULE_COLUMNS} FROM inventory_event_rule ORDER BY name ASC, id ASC");
    let rows = match sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_all(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        match map_rule_row(row) {
            Ok(item) => items.push(item),
            Err(error) => return handle_app_error(error),
        }
    }
    let total = items.len() as i64;
    (StatusCode::OK, Json(EventRuleListResponse { items, total })).into_response()
}

/// Create an event rule after fail-closed condition validation.
#[utoipa::path(
    post,
    path = "/api/v1/event-rules",
    tag = "events",
    request_body = EventRulePayload,
    responses((status = 201, description = "Event rule created", body = EventRuleEntry)),
)]
pub async fn create_event_rule(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<EventRulePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Create,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    let name = payload.name.trim();
    if name.is_empty() || name.len() > 100 || payload.object_types.is_empty() {
        return handle_app_error(AppError::Validation(
            "name (1..=100) and at least one object_type are required".to_string(),
        ));
    }
    let action_type = payload
        .action_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("webhook")
        .to_ascii_lowercase();
    if !ALLOWED_ACTION_TYPES.contains(&action_type.as_str()) {
        return handle_app_error(AppError::Validation("Unsupported event action type".into()));
    }
    let native = action_type == "native_job";
    let event_types = match validate_event_types(payload.event_types.or_else(|| {
        native.then(|| {
            ALLOWED_EVENTS
                .iter()
                .filter(|action| EventObjectVisibility::supports_action(action))
                .map(|action| (*action).to_string())
                .collect()
        })
    })) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let conditions = payload.conditions.unwrap_or_default();
    let validation = if native {
        validate_native_rule(&payload.object_types, &event_types, &conditions)
    } else {
        validate_event_conditions(&conditions)
    };
    if let Err(error) = validation {
        return handle_app_error(error);
    }
    let action_config = payload.action_config.unwrap_or_else(|| json!({}));
    let native_action = match validate_rule_action_config(&action_type, &action_config) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let author = match &native_action {
        Some(action) => match authorize_native_rule_request(&state, &request_context, action).await
        {
            Ok(user_id) => Some(user_id),
            Err(error) => return handle_app_error(error),
        },
        None => None,
    };
    let enabled = payload.enabled.unwrap_or(!native);
    let cond_json = serde_json::to_value(&conditions).unwrap_or_else(|_| json!([]));
    let sql = format!(
        "INSERT INTO inventory_event_rule ( \
             id, name, description, object_types, event_types, conditions, \
             action_type, action_config, enabled, native_job_template_id, \
             native_job_service_principal_id, native_job_author_user_id, native_job_activated_at \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, \
                   CASE WHEN $9 AND $12 IS NOT NULL THEN clock_timestamp() END) \
         RETURNING {RULE_COLUMNS}"
    );
    let row = match sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(Uuid::now_v7())
        .bind(name)
        .bind(payload.description.unwrap_or_default().trim().to_string())
        .bind(&payload.object_types)
        .bind(&event_types)
        .bind(cond_json)
        .bind(action_type)
        .bind(if native { json!({}) } else { action_config })
        .bind(enabled)
        .bind(native_action.as_ref().map(|action| action.job_template_id))
        .bind(
            native_action
                .as_ref()
                .map(|action| action.service_principal_id),
        )
        .bind(author)
        .fetch_one(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    match map_rule_row(&row) {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Reauthorize a native job rule for future events, or deactivate it.
#[utoipa::path(
    patch,
    path = "/api/v1/event-rules/{id}/native-job",
    tag = "events",
    params(("id" = Uuid, Path, description = "Event rule id")),
    request_body = NativeJobActivationPayload,
    responses((status = 200, description = "Native job rule updated", body = EventRuleEntry)),
)]
pub async fn configure_native_job_rule(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<NativeJobActivationPayload>,
) -> impl IntoResponse {
    let request = build_request_context(&request_id, Some(auth_context), &headers);
    match write_native_job_activation(&state, &request, id, payload).await {
        Ok(item) => (StatusCode::OK, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

async fn write_native_job_activation(
    state: &AppState,
    request: &RequestContext,
    id: Uuid,
    payload: NativeJobActivationPayload,
) -> Result<EventRuleEntry, AppError> {
    ensure_access(state, request, Action::Update, ResourceType::Inventory).await?;
    let author = match (payload.enabled, &payload.action_config) {
        (true, Some(action)) => {
            action.validate()?;
            let author = authorize_native_rule_request(state, request, action).await?;
            let (objects, events, conditions): (Vec<String>, Vec<String>, Value) = sqlx::query_as(
                "SELECT object_types, event_types, conditions FROM inventory_event_rule \
                  WHERE id = $1 AND revision = $2 AND action_type = 'native_job'",
            )
            .bind(id)
            .bind(payload.expected_revision)
            .fetch_optional(&state.db_pool)
            .await?
            .ok_or_else(native_rule_conflict)?;
            let conditions = serde_json::from_value::<Vec<EventRuleCondition>>(conditions)
                .map_err(|_| AppError::Validation("Invalid stored native job conditions".into()))?;
            validate_native_rule(&objects, &events, &conditions)?;
            Some(author)
        }
        (false, None) => None,
        _ => {
            return Err(AppError::Validation(
                "Enabling requires action_config; disabling must omit it".into(),
            ));
        }
    };
    let sql = format!(
        "UPDATE inventory_event_rule \
            SET enabled = $3, native_job_activated_at = CASE WHEN $3 THEN clock_timestamp() END, \
                native_job_template_id = COALESCE($4, native_job_template_id), \
                native_job_service_principal_id = COALESCE($5, native_job_service_principal_id), \
                native_job_author_user_id = COALESCE($6, native_job_author_user_id), \
                revision = revision + 1, updated_at = clock_timestamp() \
          WHERE id = $1 AND revision = $2 AND action_type = 'native_job' \
        RETURNING {RULE_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(payload.expected_revision)
        .bind(payload.enabled)
        .bind(
            payload
                .action_config
                .as_ref()
                .map(|action| action.job_template_id),
        )
        .bind(
            payload
                .action_config
                .as_ref()
                .map(|action| action.service_principal_id),
        )
        .bind(author)
        .fetch_optional(&state.db_pool)
        .await?
        .ok_or_else(native_rule_conflict)?;
    map_rule_row(&row)
}

fn native_rule_conflict() -> AppError {
    AppError::Conflict("Native job rule does not exist or its revision changed".into())
}

/// Delete an event rule.
#[utoipa::path(
    delete,
    path = "/api/v1/event-rules/{id}",
    tag = "events",
    params(("id" = Uuid, Path, description = "Event rule id")),
    responses((status = 204, description = "Event rule deleted")),
)]
pub async fn delete_event_rule(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Delete,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    let res = match sqlx::query("DELETE FROM inventory_event_rule WHERE id = $1")
        .bind(id)
        .execute(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    if res.rows_affected() == 0 {
        return handle_app_error(AppError::NotFound("Event rule not found".to_string()));
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Dry-run event rule conditions against a safe sample payload without executing any action.
#[utoipa::path(
    post,
    path = "/api/v1/event-rules/dry-run",
    tag = "events",
    request_body = EventRuleDryRunRequest,
    responses((status = 200, description = "Dry-run result", body = EventRuleDryRunResponse)),
)]
pub async fn dry_run_event_rule(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<EventRuleDryRunRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    match evaluate_rule_conditions(&payload.conditions, &payload.sample) {
        Ok(mut res) => {
            if res.matched {
                res.detail.push_str(" (dry-run only; no action executed)");
            }
            (StatusCode::OK, Json(res)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Inspect recent transactional outbox events.
#[utoipa::path(
    get,
    path = "/api/v1/event-outbox",
    tag = "events",
    responses((status = 200, description = "Outbox events", body = OutboxEventListResponse)),
)]
pub async fn list_event_outbox(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let sql = "SELECT e.id, e.event_version, e.change_id, e.object_repr, e.status, e.changed_fields, e.created_at, \
                      e.object_type, e.object_id, e.action, e.safe_projection \
                 FROM inventory_event_outbox e \
                WHERE ($1::timestamptz IS NULL OR (e.created_at, e.id) < ($1, $2)) \
                ORDER BY e.created_at DESC, e.id DESC LIMIT $3";
    let items = match visible_event_history(&state, &request_context, sql, map_outbox_row).await {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };
    let total = items.len() as i64;
    (
        StatusCode::OK,
        Json(OutboxEventListResponse { items, total }),
    )
        .into_response()
}

type EventHistoryRow = sqlx::postgres::PgRow;
const EVENT_HISTORY_LIMIT: i64 = 100;

async fn visible_event_history<T>(
    state: &AppState,
    request: &RequestContext,
    sql: &str,
    project: fn(&EventHistoryRow) -> Result<T, AppError>,
) -> Result<Vec<T>, AppError> {
    let mut visibility = EventObjectVisibility::for_request(state, request).await?;
    let mut items = Vec::new();
    if !visibility.has_read_grant() {
        return Ok(items);
    }
    let mut created_at: Option<DateTime<Utc>> = None;
    let mut id: Option<Uuid> = None;
    loop {
        // This is a database scan batch, not a visible page boundary.
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
            .bind(created_at)
            .bind(id)
            .bind(EVENT_HISTORY_LIMIT)
            .fetch_all(&state.db_pool)
            .await?;
        for row in &rows {
            if event_history_row_visible(state, &mut visibility, row).await? {
                items.push(project(row)?);
                if items.len() == EVENT_HISTORY_LIMIT as usize {
                    return Ok(items);
                }
            }
        }
        if rows.len() < EVENT_HISTORY_LIMIT as usize {
            return Ok(items);
        }
        if let Some(last) = rows.last() {
            created_at = Some(last.try_get("created_at")?);
            id = Some(last.try_get("id")?);
        }
    }
}

async fn event_history_row_visible(
    state: &AppState,
    visibility: &mut EventObjectVisibility,
    row: &EventHistoryRow,
) -> Result<bool, AppError> {
    let object_type: &str = row.try_get("object_type")?;
    let action: &str = row.try_get("action")?;
    let projection: Option<Value> = row.try_get("safe_projection")?;
    visibility
        .allows(
            state,
            object_type,
            row.try_get("object_id")?,
            action,
            projection.as_ref(),
        )
        .await
}

fn map_outbox_row(row: &EventHistoryRow) -> Result<OutboxEventEntry, AppError> {
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    Ok(OutboxEventEntry {
        id: row.try_get("id")?,
        event_version: row.try_get("event_version")?,
        change_id: row.try_get("change_id")?,
        object_type: row.try_get("object_type")?,
        object_id: row.try_get("object_id")?,
        object_repr: row.try_get("object_repr")?,
        action: row.try_get("action")?,
        status: row.try_get("status")?,
        changed_fields: row.try_get("changed_fields")?,
        created_at: created_at.to_rfc3339(),
    })
}

/// List the authenticated user's object subscriptions.
#[utoipa::path(
    get,
    path = "/api/v1/account/subscriptions",
    tag = "events",
    responses((status = 200, description = "User object subscriptions", body = ObjectSubscriptionListResponse)),
)]
pub async fn list_my_subscriptions(
    State(state): State<AppState>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
) -> impl IntoResponse {
    let user_id = caller_user_id(&auth_context);
    let rows = match sqlx::query(
        "SELECT id, object_type, object_id, event_types, created_at \
           FROM inventory_object_subscription \
          WHERE user_id = $1 ORDER BY created_at DESC, id DESC",
    )
    .bind(user_id)
    .fetch_all(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let created_at: DateTime<Utc> = match row.try_get("created_at") {
            Ok(v) => v,
            Err(e) => return handle_app_error(AppError::Database(e.to_string())),
        };
        items.push(ObjectSubscriptionEntry {
            id: row.try_get("id").unwrap_or_default(),
            object_type: row.try_get("object_type").unwrap_or_default(),
            object_id: row.try_get("object_id").unwrap_or_default(),
            event_types: row.try_get("event_types").unwrap_or_default(),
            created_at: created_at.to_rfc3339(),
        });
    }
    let total = items.len() as i64;
    (
        StatusCode::OK,
        Json(ObjectSubscriptionListResponse { items, total }),
    )
        .into_response()
}

/// Follow an inventory object to receive durable in-app notifications.
#[utoipa::path(
    post,
    path = "/api/v1/account/subscriptions",
    tag = "events",
    request_body = CreateSubscriptionPayload,
    responses((status = 201, description = "Subscribed", body = ObjectSubscriptionEntry)),
)]
pub async fn create_my_subscription(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CreateSubscriptionPayload>,
) -> impl IntoResponse {
    let user_id = caller_user_id(&auth_context);
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    let event_types = match validate_event_types(payload.event_types) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let row = match sqlx::query(
        "INSERT INTO inventory_object_subscription (id, user_id, object_type, object_id, event_types) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (user_id, object_type, object_id) \
         DO UPDATE SET event_types = EXCLUDED.event_types \
         RETURNING id, object_type, object_id, event_types, created_at",
    )
    .bind(Uuid::now_v7())
    .bind(user_id)
    .bind(payload.object_type.trim())
    .bind(payload.object_id)
    .bind(&event_types)
    .fetch_one(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    let created_at: DateTime<Utc> = match row.try_get("created_at") {
        Ok(v) => v,
        Err(e) => return handle_app_error(AppError::Database(e.to_string())),
    };
    (
        StatusCode::CREATED,
        Json(ObjectSubscriptionEntry {
            id: row.try_get("id").unwrap_or_default(),
            object_type: row.try_get("object_type").unwrap_or_default(),
            object_id: row.try_get("object_id").unwrap_or_default(),
            event_types: row.try_get("event_types").unwrap_or_default(),
            created_at: created_at.to_rfc3339(),
        }),
    )
        .into_response()
}

/// Unfollow an inventory object.
#[utoipa::path(
    delete,
    path = "/api/v1/account/subscriptions/{id}",
    tag = "events",
    params(("id" = Uuid, Path, description = "Subscription id")),
    responses((status = 204, description = "Unsubscribed")),
)]
pub async fn delete_my_subscription(
    State(state): State<AppState>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let user_id = caller_user_id(&auth_context);
    let res = match sqlx::query(
        "DELETE FROM inventory_object_subscription WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user_id)
    .execute(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    if res.rows_affected() == 0 {
        return handle_app_error(AppError::NotFound("Subscription not found".to_string()));
    }
    StatusCode::NO_CONTENT.into_response()
}

/// List durable in-app notifications for the authenticated user (gated by current Read policy).
#[utoipa::path(
    get,
    path = "/api/v1/account/notifications",
    tag = "events",
    params(NotificationListQuery),
    responses((status = 200, description = "User notification inbox", body = UserNotificationListResponse)),
)]
pub async fn list_my_notifications(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<NotificationListQuery>,
) -> impl IntoResponse {
    let user_id = caller_user_id(&auth_context);
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let unread_only = query.unread_only.unwrap_or(false);
    let rows = match sqlx::query(
        "SELECT id, event_id, object_type, object_id, object_repr, action, title, is_read, created_at \
           FROM inventory_user_notification \
          WHERE user_id = $1 AND ($2 = false OR is_read = false) \
          ORDER BY created_at DESC, id DESC LIMIT $3",
    )
    .bind(&user_id)
    .bind(unread_only)
    .bind(limit)
    .fetch_all(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    let unread_count: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM inventory_user_notification WHERE user_id = $1 AND is_read = false",
    )
    .bind(&user_id)
    .fetch_one(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(c) => c,
        Err(error) => return handle_app_error(error),
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let created_at: DateTime<Utc> = match row.try_get("created_at") {
            Ok(v) => v,
            Err(e) => return handle_app_error(AppError::Database(e.to_string())),
        };
        items.push(UserNotificationEntry {
            id: row.try_get("id").unwrap_or_default(),
            event_id: row.try_get("event_id").unwrap_or_default(),
            object_type: row.try_get("object_type").unwrap_or_default(),
            object_id: row.try_get("object_id").unwrap_or_default(),
            object_repr: row.try_get("object_repr").unwrap_or_default(),
            action: row.try_get("action").unwrap_or_default(),
            title: row.try_get("title").unwrap_or_default(),
            is_read: row.try_get("is_read").unwrap_or(false),
            created_at: created_at.to_rfc3339(),
        });
    }
    (
        StatusCode::OK,
        Json(UserNotificationListResponse {
            items,
            unread_count,
        }),
    )
        .into_response()
}

/// Mark one notification as read.
#[utoipa::path(
    post,
    path = "/api/v1/account/notifications/{id}/read",
    tag = "events",
    params(("id" = Uuid, Path, description = "Notification id")),
    responses((status = 204, description = "Marked read")),
)]
pub async fn mark_notification_read(
    State(state): State<AppState>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let user_id = caller_user_id(&auth_context);
    let res = match sqlx::query(
        "UPDATE inventory_user_notification SET is_read = true WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user_id)
    .execute(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    if res.rows_affected() == 0 {
        return handle_app_error(AppError::NotFound("Notification not found".to_string()));
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Mark all notifications for the authenticated user as read.
#[utoipa::path(
    post,
    path = "/api/v1/account/notifications/read-all",
    tag = "events",
    responses((status = 204, description = "All marked read")),
)]
pub async fn mark_all_notifications_read(
    State(state): State<AppState>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
) -> impl IntoResponse {
    let user_id = caller_user_id(&auth_context);
    if let Err(error) = sqlx::query(
        "UPDATE inventory_user_notification SET is_read = true WHERE user_id = $1 AND is_read = false",
    )
    .bind(user_id)
    .execute(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        return handle_app_error(error);
    }
    StatusCode::NO_CONTENT.into_response()
}

// ============================================================================
// Event Rule Action Deliveries (Webhook & Native Job Principal, PIP-396/397)
// ============================================================================

fn validate_rule_action_config(
    action_type: &str,
    config: &Value,
) -> Result<Option<NativeJobAction>, AppError> {
    if action_type == "native_job" {
        return NativeJobAction::parse(config.clone()).map(Some);
    }
    let Some(map) = config.as_object() else {
        return Err(AppError::Validation(
            "action_config must be a JSON object".to_string(),
        ));
    };
    if let Some(depth) = map.get("correlation_depth").and_then(Value::as_i64)
        && (!(0..=i64::from(MAX_CORRELATION_DEPTH)).contains(&depth))
    {
        return Err(AppError::Validation(format!(
            "correlation_depth must be between 0 and {MAX_CORRELATION_DEPTH}"
        )));
    }
    if action_type == "webhook"
        && let Some(url) = map.get("url").and_then(Value::as_str)
    {
        validate_data_source_url(url)?;
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventDeliveryPrincipalKind {
    User,
    ServicePrincipal,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct EventDeliveryEntry {
    pub id: Uuid,
    pub event_id: Uuid,
    pub rule_id: Uuid,
    pub action_type: String,
    pub idempotency_key: String,
    pub principal_kind: Option<EventDeliveryPrincipalKind>,
    pub principal_id: Option<Uuid>,
    pub target_ref: String,
    pub status: String,
    pub attempts: i32,
    pub max_attempts: i32,
    pub last_status_code: Option<i32>,
    pub last_error: String,
    pub correlation_depth: i32,
    pub run_group_id: Option<Uuid>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct EventDeliveryListResponse {
    pub items: Vec<EventDeliveryEntry>,
    pub total: i64,
}

fn map_delivery_row(row: &sqlx::postgres::PgRow) -> Result<EventDeliveryEntry, AppError> {
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
    let principal_kind: Option<String> = row.try_get("principal_kind")?;
    let principal_id: Option<Uuid> = row.try_get("principal_id")?;
    let principal_kind = match (principal_kind.as_deref(), principal_id) {
        (None, None) => None,
        (Some("user"), Some(_)) => Some(EventDeliveryPrincipalKind::User),
        (Some("service_principal"), Some(_)) => Some(EventDeliveryPrincipalKind::ServicePrincipal),
        _ => {
            return Err(AppError::Internal(
                "Invalid event delivery principal".into(),
            ));
        }
    };
    let key: String = row.try_get("idempotency_key")?;
    let action_type: String = row.try_get("action_type")?;
    let target: String = row.try_get("target_ref")?;
    let error: String = row.try_get("last_error")?;
    Ok(EventDeliveryEntry {
        id: row.try_get("id")?,
        event_id: row.try_get("event_id")?,
        rule_id: row.try_get("rule_id")?,
        idempotency_key: if key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()) {
            key
        } else {
            String::new()
        },
        principal_kind,
        principal_id,
        target_ref: if action_type == "native_job" {
            Uuid::parse_str(&target)
                .map(|id| id.to_string())
                .unwrap_or_default()
        } else {
            String::new()
        },
        action_type,
        status: row.try_get("status")?,
        attempts: row.try_get("attempts")?,
        max_attempts: row.try_get("max_attempts")?,
        last_status_code: row.try_get("last_status_code")?,
        last_error: match error.as_str() {
            "" | "launch_not_authorized" | "invalid_launch" | "launch_unavailable" => error,
            _ => "delivery_error".into(),
        },
        correlation_depth: row.try_get("correlation_depth")?,
        run_group_id: row.try_get("run_group_id")?,
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

const DELIVERY_COLUMNS: &str = "d.id, d.event_id, d.rule_id, d.action_type, d.idempotency_key, \
    d.principal_kind, d.principal_id, d.target_ref, d.status, d.attempts, d.max_attempts, \
    d.last_status_code, d.last_error, d.correlation_depth, d.run_group_id, d.created_at, d.updated_at";

/// List event rule action deliveries (webhook & restricted native job runs).
#[utoipa::path(
    get,
    path = "/api/v1/event-rules/deliveries",
    tag = "events",
    responses((status = 200, description = "Event deliveries listed", body = EventDeliveryListResponse)),
)]
pub async fn list_event_deliveries(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let sql = format!(
        "SELECT {DELIVERY_COLUMNS}, e.object_type, e.object_id, e.action, e.safe_projection \
           FROM inventory_event_delivery d JOIN inventory_event_outbox e ON e.id = d.event_id \
          WHERE ($1::timestamptz IS NULL OR (d.created_at, d.id) < ($1, $2)) \
          ORDER BY d.created_at DESC, d.id DESC LIMIT $3"
    );
    let items = match visible_event_history(&state, &request_context, &sql, map_delivery_row).await
    {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };
    let total = items.len() as i64;
    (
        StatusCode::OK,
        Json(EventDeliveryListResponse { items, total }),
    )
        .into_response()
}

/// Retry an eligible failed delivery. Native jobs must have attempts remaining.
#[utoipa::path(
    post,
    path = "/api/v1/event-rules/deliveries/{id}/retry",
    tag = "events",
    params(("id" = Uuid, Path, description = "Delivery id")),
    responses((status = 200, description = "Delivery queued for retry", body = EventDeliveryEntry)),
)]
pub async fn retry_event_delivery(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    match change_delivery_status(&state, &request_context, id, true).await {
        Ok(item) => (StatusCode::OK, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Cancel a queued delivery before execution.
#[utoipa::path(
    post,
    path = "/api/v1/event-rules/deliveries/{id}/cancel",
    tag = "events",
    params(("id" = Uuid, Path, description = "Delivery id")),
    responses((status = 200, description = "Delivery canceled", body = EventDeliveryEntry)),
)]
pub async fn cancel_event_delivery(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    match change_delivery_status(&state, &request_context, id, false).await {
        Ok(item) => (StatusCode::OK, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

async fn change_delivery_status(
    state: &AppState,
    request: &RequestContext,
    id: Uuid,
    retry: bool,
) -> Result<EventDeliveryEntry, AppError> {
    ensure_access(state, request, Action::Update, ResourceType::Inventory).await?;
    let not_eligible =
        || AppError::Conflict("Delivery not found or not eligible for this operation".into());
    let row = sqlx::query(
        "SELECT d.action_type, d.native_job_rule_revision, d.principal_id, d.target_ref, \
                e.object_type, e.object_id, e.action, e.safe_projection \
           FROM inventory_event_delivery d JOIN inventory_event_outbox e ON e.id = d.event_id \
          WHERE d.id = $1",
    )
    .bind(id)
    .fetch_optional(&state.db_pool)
    .await?
    .ok_or_else(not_eligible)?;
    let mut visibility = EventObjectVisibility::for_request(state, request).await?;
    if !event_history_row_visible(state, &mut visibility, &row).await? {
        return Err(not_eligible());
    }
    let revision: Option<i64> = row.try_get("native_job_rule_revision")?;
    if retry && row.try_get::<&str, _>("action_type")? == "native_job" {
        if revision.is_none() {
            return Err(not_eligible());
        }
        let job_template_id =
            Uuid::parse_str(row.try_get("target_ref")?).map_err(|_| not_eligible())?;
        let service_principal_id = row
            .try_get::<Option<Uuid>, _>("principal_id")?
            .ok_or_else(not_eligible)?;
        let action = NativeJobAction {
            job_template_id,
            service_principal_id,
        };
        authorize_native_rule_request(state, request, &action).await?;
    }
    let sql = format!(
        "UPDATE inventory_event_delivery d \
            SET status = CASE WHEN $2 THEN 'queued' ELSE 'canceled' END, \
                last_error = CASE WHEN $2 AND d.action_type = 'native_job' THEN '' ELSE d.last_error END, \
                updated_at = clock_timestamp() \
          WHERE d.id = $1 AND d.run_group_id IS NULL AND ( \
                (NOT $2 AND d.status = 'queued') OR \
                ($2 AND d.status IN ('failed', 'dead_letter') AND ( \
                    d.action_type = 'webhook' OR (d.action_type = 'native_job' AND \
                    d.native_job_rule_revision = $3 AND d.attempts < d.max_attempts AND EXISTS ( \
                        SELECT 1 FROM inventory_event_outbox e, inventory_event_rule r \
                         WHERE e.id = d.event_id AND r.id = d.rule_id \
                           AND e.native_job_eligible AND e.created_at > r.native_job_activated_at \
                           AND r.action_type = 'native_job' AND r.enabled AND r.revision = $3 \
                           AND r.native_job_service_principal_id = d.principal_id \
                           AND r.native_job_template_id::text = d.target_ref \
                    )) \
                ))) \
          RETURNING {DELIVERY_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(retry)
        .bind(revision)
        .fetch_optional(&state.db_pool)
        .await?
        .ok_or_else(not_eligible)?;
    map_delivery_row(&row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contexts::event_rules::delivery_idempotency_key;

    #[test]
    fn dry_run_evaluates_conditions_and_fails_closed_on_unknown_op_or_secret_field() {
        let sample = json!({
            "status": "active",
            "site": { "name": "dc-1" },
            "tags": ["prod", "edge"]
        });
        let conds = vec![
            EventRuleCondition {
                field: "status".to_string(),
                operator: "eq".to_string(),
                value: json!("active"),
            },
            EventRuleCondition {
                field: "site.name".to_string(),
                operator: "in".to_string(),
                value: json!(["dc-1", "dc-2"]),
            },
            EventRuleCondition {
                field: "tags".to_string(),
                operator: "contains".to_string(),
                value: json!("prod"),
            },
        ];
        let ok = evaluate_rule_conditions(&conds, &sample).expect("eval ok");
        assert!(ok.matched);

        let bad_op = vec![EventRuleCondition {
            field: "status".to_string(),
            operator: "regex_eval".to_string(),
            value: json!(".*"),
        }];
        assert!(evaluate_rule_conditions(&bad_op, &sample).is_err());

        let secret_field = vec![EventRuleCondition {
            field: "auth.secret_token".to_string(),
            operator: "exists".to_string(),
            value: json!(true),
        }];
        assert!(evaluate_rule_conditions(&secret_field, &sample).is_err());
    }

    #[test]
    fn enforces_webhook_ssrf_native_job_principal_and_loop_depth_guard() {
        assert!(
            validate_rule_action_config(
                "webhook",
                &json!({ "url": "https://hooks.example.com/notify" })
            )
            .is_ok()
        );
        assert!(
            validate_rule_action_config(
                "webhook",
                &json!({ "url": "https://169.254.169.254/latest" })
            )
            .is_err()
        );
        assert!(
            validate_rule_action_config(
                "native_job",
                &json!({
                    "job_template_id": "11111111-1111-4111-8111-111111111111",
                     "service_principal_id": "22222222-2222-4222-8222-222222222222"
                })
            )
            .is_ok()
        );
        assert!(
            validate_rule_action_config(
                "native_job",
                &json!({
                    "job_template_id": "11111111-1111-4111-8111-111111111111",
                    "correlation_depth": 1
                })
            )
            .is_err()
        );
        assert!(
            validate_rule_action_config(
                "webhook",
                &json!({
                    "url": "https://hooks.example.com/notify",
                    "correlation_depth": 4
                })
            )
            .is_err()
        );

        let e = Uuid::now_v7();
        let r = Uuid::now_v7();
        assert_eq!(
            delivery_idempotency_key(e, r, "webhook"),
            delivery_idempotency_key(e, r, "webhook")
        );
    }
}
