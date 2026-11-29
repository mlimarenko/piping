//! Private per-user inventory object bookmarks stored in `public.user_preferences`
//! under key `inventory.bookmarks` (PIP-391).
//!
//! Bookmarks are strictly private to the authenticated user, idempotent on add
//! and remove, and never act as a second notification subscription model.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;

use super::super::ensure_access;

const BOOKMARKS_PREF_KEY: &str = "inventory.bookmarks";
const MAX_BOOKMARKS_PER_USER: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct InventoryBookmarkItem {
    pub object_type: String,
    pub object_id: Uuid,
    pub entity_key: String,
    pub label: String,
    pub created_at: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct InventoryBookmarkUpsertRequest {
    pub object_type: String,
    pub object_id: Uuid,
    pub entity_key: String,
    pub label: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct InventoryBookmarkListResponse {
    pub items: Vec<InventoryBookmarkItem>,
    pub total: usize,
}

fn is_valid_object_type(value: &str) -> bool {
    let Some((app, model)) = value.split_once('.') else {
        return false;
    };
    !app.is_empty()
        && !model.is_empty()
        && app.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        && model.chars().all(|c| c.is_ascii_lowercase() || c == '_')
}

fn normalize_upsert(
    payload: InventoryBookmarkUpsertRequest,
) -> Result<(String, Uuid, String, String), AppError> {
    let object_type = payload.object_type.trim().to_ascii_lowercase();
    if !is_valid_object_type(&object_type) {
        return Err(AppError::Validation(format!(
            "object_type `{}` must use canonical `app_label.model` format",
            payload.object_type
        )));
    }
    let entity_key = payload.entity_key.trim().to_string();
    if entity_key.is_empty() || entity_key.len() > 80 {
        return Err(AppError::Validation(
            "entity_key must be between 1 and 80 characters".to_string(),
        ));
    }
    let label = payload.label.trim().to_string();
    if label.is_empty() || label.len() > 200 {
        return Err(AppError::Validation(
            "label must be between 1 and 200 characters".to_string(),
        ));
    }
    Ok((object_type, payload.object_id, entity_key, label))
}

fn upsert_bookmark_in_list(
    mut items: Vec<InventoryBookmarkItem>,
    object_type: String,
    object_id: Uuid,
    entity_key: String,
    label: String,
    now: String,
) -> Result<(Vec<InventoryBookmarkItem>, InventoryBookmarkItem), AppError> {
    if let Some(existing) = items
        .iter_mut()
        .find(|item| item.object_type == object_type && item.object_id == object_id)
    {
        existing.entity_key = entity_key;
        existing.label = label;
        let updated = existing.clone();
        return Ok((items, updated));
    }

    if items.len() >= MAX_BOOKMARKS_PER_USER {
        return Err(AppError::Validation(format!(
            "bookmark limit reached ({MAX_BOOKMARKS_PER_USER})"
        )));
    }

    let created = InventoryBookmarkItem {
        object_type,
        object_id,
        entity_key,
        label,
        created_at: now,
    };
    items.insert(0, created.clone());
    Ok((items, created))
}

fn remove_bookmark_from_list(
    mut items: Vec<InventoryBookmarkItem>,
    object_type: &str,
    object_id: Uuid,
) -> Vec<InventoryBookmarkItem> {
    items.retain(|item| !(item.object_type == object_type && item.object_id == object_id));
    items
}

async fn load_user_bookmarks(
    pool: &sqlx::PgPool,
    user_id: Uuid,
) -> Result<Vec<InventoryBookmarkItem>, AppError> {
    let raw: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT value FROM public.user_preferences WHERE user_id = $1 AND key = $2",
    )
    .bind(user_id)
    .bind(BOOKMARKS_PREF_KEY)
    .fetch_optional(pool)
    .await?;
    let Some(value) = raw else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_value(value).unwrap_or_default())
}

async fn save_user_bookmarks(
    pool: &sqlx::PgPool,
    user_id: Uuid,
    items: &[InventoryBookmarkItem],
) -> Result<(), AppError> {
    let value = serde_json::to_value(items).map_err(|e| AppError::Validation(e.to_string()))?;
    sqlx::query(
        r#"
        INSERT INTO public.user_preferences (user_id, key, value, updated_at)
        VALUES ($1, $2, $3, NOW())
        ON CONFLICT (user_id, key)
        DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()
        "#,
    )
    .bind(user_id)
    .bind(BOOKMARKS_PREF_KEY)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

/// List private inventory bookmarks for the authenticated user.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/bookmarks",
    tag = "inventory",
    responses(
        (status = 200, description = "Private bookmarks for the authenticated user", body = InventoryBookmarkListResponse),
        (status = "4XX", description = "Request rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_inventory_bookmarks(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
) -> impl IntoResponse {
    let Some(caller_id) = auth_context.user_id else {
        return handle_app_error(AppError::Auth("Authentication required".to_string()));
    };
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

    match load_user_bookmarks(&state.db_pool, caller_id).await {
        Ok(items) => {
            let total = items.len();
            (
                StatusCode::OK,
                Json(InventoryBookmarkListResponse { items, total }),
            )
                .into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Idempotently add or update a private inventory object bookmark.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/bookmarks",
    tag = "inventory",
    request_body = InventoryBookmarkUpsertRequest,
    responses(
        (status = 200, description = "Bookmark saved idempotently", body = InventoryBookmarkItem),
        (status = 400, description = "Validation error", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn upsert_inventory_bookmark(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<InventoryBookmarkUpsertRequest>,
) -> impl IntoResponse {
    let Some(caller_id) = auth_context.user_id else {
        return handle_app_error(AppError::Auth("Authentication required".to_string()));
    };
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

    let (object_type, object_id, entity_key, label) = match normalize_upsert(payload) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };

    let current = match load_user_bookmarks(&state.db_pool, caller_id).await {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let (next, item) = match upsert_bookmark_in_list(
        current,
        object_type,
        object_id,
        entity_key,
        label,
        Utc::now().to_rfc3339(),
    ) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };

    if let Err(error) = save_user_bookmarks(&state.db_pool, caller_id, &next).await {
        return handle_app_error(error);
    }

    (StatusCode::OK, Json(item)).into_response()
}

/// Idempotently remove a private inventory object bookmark.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/bookmarks/{object_type}/{object_id}",
    tag = "inventory",
    params(
        ("object_type" = String, Path, description = "Canonical object type token (e.g. dcim.device)"),
        ("object_id" = Uuid, Path, description = "Object id"),
    ),
    responses(
        (status = 204, description = "Bookmark removed idempotently"),
        (status = 400, description = "Validation error", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_inventory_bookmark(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path((object_type, object_id)): Path<(String, Uuid)>,
) -> impl IntoResponse {
    let Some(caller_id) = auth_context.user_id else {
        return handle_app_error(AppError::Auth("Authentication required".to_string()));
    };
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

    let normalized_type = object_type.trim().to_ascii_lowercase();
    if !is_valid_object_type(&normalized_type) {
        return handle_app_error(AppError::Validation(format!(
            "object_type `{object_type}` must use canonical `app_label.model` format"
        )));
    }

    let current = match load_user_bookmarks(&state.db_pool, caller_id).await {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let next = remove_bookmark_from_list(current, &normalized_type, object_id);
    if let Err(error) = save_user_bookmarks(&state.db_pool, caller_id, &next).await {
        return handle_app_error(error);
    }

    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmark_add_and_remove_are_idempotent() {
        let id = Uuid::from_u128(42);
        let (list, first) = upsert_bookmark_in_list(
            Vec::new(),
            "dcim.device".to_string(),
            id,
            "Devices".to_string(),
            "edge-01".to_string(),
            "2026-11-22T00:00:00Z".to_string(),
        )
        .expect("add bookmark");
        assert_eq!(list.len(), 1);
        assert_eq!(first.label, "edge-01");

        // Re-adding the same object updates in place without duplicating.
        let (list, second) = upsert_bookmark_in_list(
            list,
            "dcim.device".to_string(),
            id,
            "Devices".to_string(),
            "edge-01-renamed".to_string(),
            "2026-11-22T00:01:00Z".to_string(),
        )
        .expect("idempotent re-add");
        assert_eq!(list.len(), 1);
        assert_eq!(second.label, "edge-01-renamed");

        // Removing twice stays empty without error.
        let list = remove_bookmark_from_list(list, "dcim.device", id);
        assert!(list.is_empty());
        let list = remove_bookmark_from_list(list, "dcim.device", id);
        assert!(list.is_empty());
    }
}
