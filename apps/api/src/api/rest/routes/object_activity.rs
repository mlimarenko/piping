//! Object change history and manual journal entries API (`PIP-369`, `PIP-370`).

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

use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::permission_helpers::ensure_access;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};

const JOURNAL_KINDS: &[&str] = &["info", "success", "warning", "danger"];

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ObjectChangeEntry {
    pub id: Uuid,
    pub object_type: String,
    pub object_id: Uuid,
    pub object_repr: String,
    pub action: String,
    pub actor_id: Option<String>,
    pub request_id: Option<String>,
    pub prechange_data: Option<Value>,
    pub postchange_data: Option<Value>,
    pub changed_fields: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct JournalEntry {
    pub id: Uuid,
    pub object_type: String,
    pub object_id: Uuid,
    pub kind: String,
    pub comments: String,
    pub author_id: String,
    pub author_name: String,
    pub edit_history: Value,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ObjectActivityQuery {
    pub object_type: String,
    pub object_id: Uuid,
    pub filter: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ObjectActivityResponse {
    pub object_type: String,
    pub object_id: Uuid,
    pub changes: Vec<ObjectChangeEntry>,
    pub entries: Vec<JournalEntry>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct CreateJournalEntryPayload {
    pub object_type: String,
    pub object_id: Uuid,
    #[serde(default)]
    pub kind: Option<String>,
    pub comments: String,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct UpdateJournalEntryPayload {
    #[serde(default)]
    pub kind: Option<String>,
    pub comments: String,
}

fn map_change_row(row: &sqlx::postgres::PgRow) -> Result<ObjectChangeEntry, AppError> {
    let created_at: DateTime<Utc> = row
        .try_get("created_at")
        .map_err(|e| AppError::Database(format!("inventory_object_change.created_at: {e}")))?;
    Ok(ObjectChangeEntry {
        id: row.try_get("id")?,
        object_type: row.try_get("object_type")?,
        object_id: row.try_get("object_id")?,
        object_repr: row.try_get("object_repr")?,
        action: row.try_get("action")?,
        actor_id: row.try_get("actor_id")?,
        request_id: row.try_get("request_id")?,
        prechange_data: row.try_get("prechange_data")?,
        postchange_data: row.try_get("postchange_data")?,
        changed_fields: row.try_get("changed_fields")?,
        created_at: created_at.to_rfc3339(),
    })
}

fn map_journal_row(row: &sqlx::postgres::PgRow) -> Result<JournalEntry, AppError> {
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
    Ok(JournalEntry {
        id: row.try_get("id")?,
        object_type: row.try_get("object_type")?,
        object_id: row.try_get("object_id")?,
        kind: row.try_get("kind")?,
        comments: row.try_get("comments")?,
        author_id: row.try_get("author_id")?,
        author_name: row.try_get("author_name")?,
        edit_history: row.try_get("edit_history")?,
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

fn normalize_journal_kind(raw: Option<&str>) -> Result<String, AppError> {
    let kind = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("info")
        .to_ascii_lowercase();
    if !JOURNAL_KINDS.contains(&kind.as_str()) {
        return Err(AppError::Validation(format!(
            "invalid journal entry kind `{kind}`; expected info, success, warning, or danger"
        )));
    }
    Ok(kind)
}

/// List object change diffs and manual journal entries for one inventory object.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/activity",
    tag = "inventory",
    params(ObjectActivityQuery),
    responses(
        (status = 200, description = "Object activity feed", body = ObjectActivityResponse),
    ),
)]
pub async fn get_object_activity(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ObjectActivityQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) =
        ensure_access(&state, &request_context, Action::Read, ResourceType::Inventory).await
    {
        return handle_app_error(error);
    }

    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let filter = query
        .filter
        .as_deref()
        .map(str::trim)
        .unwrap_or("all")
        .to_ascii_lowercase();

    let mut changes = Vec::new();
    if filter == "all" || filter == "changes" {
        let rows = match sqlx::query(
            "SELECT id, object_type, object_id, object_repr, action, actor_id, request_id, \
                    prechange_data, postchange_data, changed_fields, created_at \
               FROM inventory_object_change \
              WHERE object_type = $1 AND object_id = $2 \
              ORDER BY created_at DESC, id DESC \
              LIMIT $3",
        )
        .bind(query.object_type.trim())
        .bind(query.object_id)
        .bind(limit)
        .fetch_all(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
        {
            Ok(rows) => rows,
            Err(error) => return handle_app_error(error),
        };
        for row in &rows {
            match map_change_row(row) {
                Ok(item) => changes.push(item),
                Err(error) => return handle_app_error(error),
            }
        }
    }

    let mut entries = Vec::new();
    if filter == "all" || filter == "entries" {
        let rows = match sqlx::query(
            "SELECT id, object_type, object_id, kind, comments, author_id, author_name, \
                    edit_history, created_at, updated_at \
               FROM inventory_journal_entry \
              WHERE object_type = $1 AND object_id = $2 \
              ORDER BY created_at DESC, id DESC \
              LIMIT $3",
        )
        .bind(query.object_type.trim())
        .bind(query.object_id)
        .bind(limit)
        .fetch_all(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
        {
            Ok(rows) => rows,
            Err(error) => return handle_app_error(error),
        };
        for row in &rows {
            match map_journal_row(row) {
                Ok(item) => entries.push(item),
                Err(error) => return handle_app_error(error),
            }
        }
    }

    (
        StatusCode::OK,
        Json(ObjectActivityResponse {
            object_type: query.object_type,
            object_id: query.object_id,
            changes,
            entries,
        }),
    )
        .into_response()
}

fn caller_identity(auth: &AuthContext) -> String {
    auth.user_id
        .map(|id| id.to_string())
        .or_else(|| auth.api_token_id.clone())
        .unwrap_or_else(|| auth.auth_method.clone())
}

/// Create a manual journal entry on an inventory object.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/journal-entries",
    tag = "inventory",
    request_body = CreateJournalEntryPayload,
    responses(
        (status = 201, description = "Journal entry created", body = JournalEntry),
    ),
)]
pub async fn create_journal_entry(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CreateJournalEntryPayload>,
) -> impl IntoResponse {
    let author_id = caller_identity(&auth_context);
    let author_name = author_id.clone();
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

    let object_type = payload.object_type.trim();
    let comments = payload.comments.trim();
    if object_type.is_empty() || comments.is_empty() || comments.len() > 8192 {
        return handle_app_error(AppError::Validation(
            "object_type and non-empty comments (<= 8192 chars) are required".to_string(),
        ));
    }
    let kind = match normalize_journal_kind(payload.kind.as_deref()) {
        Ok(k) => k,
        Err(error) => return handle_app_error(error),
    };

    let row = match sqlx::query(
        "INSERT INTO inventory_journal_entry ( \
             id, object_type, object_id, kind, comments, author_id, author_name \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7) \
         RETURNING id, object_type, object_id, kind, comments, author_id, author_name, \
                   edit_history, created_at, updated_at",
    )
    .bind(Uuid::now_v7())
    .bind(object_type)
    .bind(payload.object_id)
    .bind(kind)
    .bind(comments)
    .bind(author_id)
    .bind(author_name)
    .fetch_one(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(row) => row,
        Err(error) => return handle_app_error(error),
    };
    match map_journal_row(&row) {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update an existing journal entry. Editing another author's entry is forbidden;
/// prior comments are preserved in `edit_history`.
#[utoipa::path(
    patch,
    path = "/api/v1/inventory/journal-entries/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Journal entry id")),
    request_body = UpdateJournalEntryPayload,
    responses(
        (status = 200, description = "Journal entry updated", body = JournalEntry),
    ),
)]
pub async fn update_journal_entry(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<UpdateJournalEntryPayload>,
) -> impl IntoResponse {
    let caller_id = caller_identity(&auth_context);
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Update,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }

    let comments = payload.comments.trim();
    if comments.is_empty() || comments.len() > 8192 {
        return handle_app_error(AppError::Validation(
            "non-empty comments (<= 8192 chars) are required".to_string(),
        ));
    }

    let mut tx = match state.db_pool.begin().await.map_err(classify_sqlx_error_owned) {
        Ok(tx) => tx,
        Err(error) => return handle_app_error(error),
    };
    let existing = match sqlx::query(
        "SELECT author_id, kind, comments, edit_history \
           FROM inventory_journal_entry WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            return handle_app_error(AppError::NotFound("Journal entry not found".to_string()));
        }
        Err(error) => return handle_app_error(error),
    };

    let author_id: String = match existing.try_get("author_id") {
        Ok(v) => v,
        Err(e) => return handle_app_error(AppError::Database(e.to_string())),
    };
    if author_id != caller_id {
        return handle_app_error(AppError::Forbidden(
            "cannot edit another user's journal entry".to_string(),
        ));
    }
    let prev_kind: String = existing.try_get("kind").unwrap_or_else(|_| "info".to_string());
    let prev_comments: String = existing.try_get("comments").unwrap_or_default();
    let mut history: Vec<Value> = existing
        .try_get::<Value, _>("edit_history")
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    history.push(json!({
        "edited_at": Utc::now().to_rfc3339(),
        "previous_kind": prev_kind,
        "previous_comments": prev_comments,
    }));

    let next_kind = match normalize_journal_kind(payload.kind.as_deref().or(Some(&prev_kind))) {
        Ok(k) => k,
        Err(error) => return handle_app_error(error),
    };

    let row = match sqlx::query(
        "UPDATE inventory_journal_entry \
            SET kind = $2, comments = $3, edit_history = $4, updated_at = now() \
          WHERE id = $1 \
      RETURNING id, object_type, object_id, kind, comments, author_id, author_name, \
                edit_history, created_at, updated_at",
    )
    .bind(id)
    .bind(next_kind)
    .bind(comments)
    .bind(Value::Array(history))
    .fetch_one(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(row) => row,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = tx.commit().await.map_err(classify_sqlx_error_owned) {
        return handle_app_error(error);
    }
    match map_journal_row(&row) {
        Ok(item) => (StatusCode::OK, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a journal entry (only the author may delete their own entry).
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/journal-entries/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Journal entry id")),
    responses(
        (status = 204, description = "Journal entry deleted"),
    ),
)]
pub async fn delete_journal_entry(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let caller_id = caller_identity(&auth_context);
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
    let author_id: Option<String> = match sqlx::query_scalar(
        "SELECT author_id FROM inventory_journal_entry WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let Some(author_id) = author_id else {
        return handle_app_error(AppError::NotFound("Journal entry not found".to_string()));
    };
    if author_id != caller_id {
        return handle_app_error(AppError::Forbidden(
            "cannot delete another user's journal entry".to_string(),
        ));
    }
    if let Err(error) = sqlx::query("DELETE FROM inventory_journal_entry WHERE id = $1")
        .bind(id)
        .execute(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        return handle_app_error(error);
    }
    StatusCode::NO_CONTENT.into_response()
}
