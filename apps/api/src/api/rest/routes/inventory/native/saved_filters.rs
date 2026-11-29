//! REST handlers and typed query AST owner for `/api/v1/inventory/saved-filters*`
//! (PIP-390 / PIP-418).
//!
//! Saved filters store a structured, validated query AST — never executable SQL
//! or opaque URL strings — scoped to canonical inventory content types with
//! private/shared visibility and owner-enforced mutations.

use std::collections::BTreeMap;

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;

use super::super::ensure_access;

const MAX_FILTER_CLAUSES: usize = 64;
const MAX_VALUES_PER_CLAUSE: usize = 100;
const MAX_SEARCH_LEN: usize = 256;

/// Optional view-state extension for graph/diagram surfaces (e.g. Dataflow, PIP-418)
/// stored inside the same canonical saved-filter owner (never a second CRUD).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SavedFilterViewAst {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_id: Option<String>,
}

/// Typed inventory query AST. Never stores raw SQL or raw URL strings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SavedFilterQueryAst {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<String>,
    #[serde(default)]
    pub filters: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<SavedFilterViewAst>,
}

/// Structured validation finding for a saved-filter AST (e.g. deleted field or
/// malformed clause), returned so the operator can repair the draft without
/// losing it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SavedFilterValidationIssue {
    pub field: String,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct SavedFilterWriteRequest {
    pub name: String,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    pub object_types: Vec<String>,
    #[serde(default)]
    pub visibility: Option<String>,
    #[serde(default)]
    pub is_default: Option<bool>,
    pub query_ast: SavedFilterQueryAst,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct SavedFilterListQuery {
    pub object_type: Option<String>,
    pub visibility: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SavedFilterResponse {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub description: String,
    pub object_types: Vec<String>,
    pub visibility: String,
    pub owner_user_id: Uuid,
    pub is_default: bool,
    pub query_ast: SavedFilterQueryAst,
    pub validation_issues: Vec<SavedFilterValidationIssue>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SavedFilterListResponse {
    pub items: Vec<SavedFilterResponse>,
    pub total: usize,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SavedFilterValidateResponse {
    pub valid: bool,
    pub issues: Vec<SavedFilterValidationIssue>,
}

fn normalize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn is_valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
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

/// Validate a typed query AST without executing it. Returns structured issues
/// so both write guards and read-time drift reports share one canonical owner.
pub fn validate_query_ast(ast: &SavedFilterQueryAst) -> Vec<SavedFilterValidationIssue> {
    let mut issues = Vec::new();

    if let Some(search) = ast.search.as_deref()
        && search.len() > MAX_SEARCH_LEN
    {
        issues.push(SavedFilterValidationIssue {
            field: "search".to_string(),
            code: "search_too_long".to_string(),
            message: format!("search query exceeds {MAX_SEARCH_LEN} characters"),
        });
    }

    if let Some(sort) = ast.sort.as_deref()
        && !sort.is_empty()
        && !is_valid_token(sort)
    {
        issues.push(SavedFilterValidationIssue {
            field: "sort".to_string(),
            code: "invalid_sort_field".to_string(),
            message: format!("sort field `{sort}` contains unsupported characters"),
        });
    }

    if let Some(order) = ast.order.as_deref()
        && !order.is_empty()
        && !matches!(order, "asc" | "desc")
    {
        issues.push(SavedFilterValidationIssue {
            field: "order".to_string(),
            code: "invalid_sort_order".to_string(),
            message: "sort order must be `asc` or `desc`".to_string(),
        });
    }

    if ast.filters.len() > MAX_FILTER_CLAUSES {
        issues.push(SavedFilterValidationIssue {
            field: "filters".to_string(),
            code: "too_many_clauses".to_string(),
            message: format!("at most {MAX_FILTER_CLAUSES} filter clauses are allowed"),
        });
    }

    for (key, values) in &ast.filters {
        if !is_valid_token(key) {
            issues.push(SavedFilterValidationIssue {
                field: format!("filters.{key}"),
                code: "invalid_filter_field".to_string(),
                message: format!("filter field `{key}` must be an identifier token, not raw SQL"),
            });
        }
        if values.len() > MAX_VALUES_PER_CLAUSE {
            issues.push(SavedFilterValidationIssue {
                field: format!("filters.{key}"),
                code: "too_many_values".to_string(),
                message: format!("filter `{key}` exceeds {MAX_VALUES_PER_CLAUSE} values"),
            });
        }
    }

    if let Some(view) = &ast.view {
        if let Some(mode) = view.mode.as_deref()
            && !mode.is_empty()
            && !is_valid_token(mode)
        {
            issues.push(SavedFilterValidationIssue {
                field: "view.mode".to_string(),
                code: "invalid_view_mode".to_string(),
                message: format!("view mode `{mode}` is invalid"),
            });
        }
        if let Some(kind) = view.focus_kind.as_deref()
            && !kind.is_empty()
            && !is_valid_token(kind)
        {
            issues.push(SavedFilterValidationIssue {
                field: "view.focus_kind".to_string(),
                code: "invalid_focus_kind".to_string(),
                message: format!("focus_kind `{kind}` is invalid"),
            });
        }
    }

    issues
}

fn normalize_write_request(
    payload: SavedFilterWriteRequest,
) -> Result<
    (
        String,
        String,
        String,
        Vec<String>,
        String,
        bool,
        SavedFilterQueryAst,
    ),
    AppError,
> {
    let name = payload.name.trim().to_string();
    if name.is_empty() || name.len() > 120 {
        return Err(AppError::Validation(
            "name must be between 1 and 120 characters".to_string(),
        ));
    }
    let slug = normalize_slug(payload.slug.as_deref().unwrap_or(&name));
    if slug.is_empty() || slug.len() > 120 {
        return Err(AppError::Validation(
            "slug must contain letters or digits".to_string(),
        ));
    }
    let description = payload.description.unwrap_or_default().trim().to_string();
    let mut object_types = Vec::new();
    for raw in payload.object_types {
        let token = raw.trim().to_ascii_lowercase();
        if !is_valid_object_type(&token) {
            return Err(AppError::Validation(format!(
                "object_type `{raw}` must use canonical `app_label.model` format"
            )));
        }
        if !object_types.contains(&token) {
            object_types.push(token);
        }
    }
    if object_types.is_empty() {
        return Err(AppError::Validation(
            "at least one canonical object_type is required".to_string(),
        ));
    }
    let visibility = match payload
        .visibility
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("private") => "private".to_string(),
        Some("shared") => "shared".to_string(),
        Some(other) => {
            return Err(AppError::Validation(format!(
                "visibility `{other}` must be `private` or `shared`"
            )));
        }
    };

    let issues = validate_query_ast(&payload.query_ast);
    if let Some(first) = issues.first() {
        return Err(AppError::Validation(format!(
            "invalid saved-filter query_ast ({}): {}",
            first.field, first.message
        )));
    }

    Ok((
        name,
        slug,
        description,
        object_types,
        visibility,
        payload.is_default.unwrap_or(false),
        payload.query_ast,
    ))
}

fn can_modify_filter(
    caller_id: Uuid,
    caller_is_admin: bool,
    owner_user_id: Uuid,
    visibility: &str,
) -> Result<(), AppError> {
    if owner_user_id == caller_id {
        return Ok(());
    }
    if visibility == "shared" {
        if caller_is_admin {
            return Ok(());
        }
        return Err(AppError::Forbidden(
            "Only the owner or an administrator can modify a shared saved filter".to_string(),
        ));
    }
    // Never confirm existence of another user's private filter.
    Err(AppError::NotFound("Saved filter not found".to_string()))
}

fn row_to_response(row: &sqlx::postgres::PgRow) -> Result<SavedFilterResponse, AppError> {
    let raw_ast: serde_json::Value = row.try_get("query_ast")?;
    let query_ast: SavedFilterQueryAst = serde_json::from_value(raw_ast).unwrap_or_default();
    let validation_issues = validate_query_ast(&query_ast);
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
    Ok(SavedFilterResponse {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        slug: row.try_get("slug")?,
        description: row.try_get("description")?,
        object_types: row.try_get("object_types")?,
        visibility: row.try_get("visibility")?,
        owner_user_id: row.try_get("owner_user_id")?,
        is_default: row.try_get("is_default")?,
        query_ast,
        validation_issues,
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

/// List saved filters visible to the authenticated user (own private + shared).
#[utoipa::path(
    get,
    path = "/api/v1/inventory/saved-filters",
    tag = "inventory",
    params(SavedFilterListQuery),
    responses(
        (status = 200, description = "Visible saved filters", body = SavedFilterListResponse),
        (status = "4XX", description = "Request rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_saved_filters(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<SavedFilterListQuery>,
) -> impl IntoResponse {
    let Some(caller_id) = auth_context.user_id else {
        return handle_app_error(AppError::Auth(
            "Authentication required".to_string(),
        ));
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

    let object_type = query
        .object_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let visibility = query
        .visibility
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let rows = match sqlx::query(
        r#"
        SELECT id, name, slug, description, object_types, visibility,
               owner_user_id, is_default, query_ast, created_at, updated_at
        FROM inventory_saved_filter
        WHERE (owner_user_id = $1 OR visibility = 'shared')
          AND ($2::text IS NULL OR $2 = ANY(object_types))
          AND ($3::text IS NULL OR visibility = $3)
        ORDER BY is_default DESC, visibility ASC, name ASC, id ASC
        "#,
    )
    .bind(caller_id)
    .bind(object_type)
    .bind(visibility)
    .fetch_all(&state.db_pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => return handle_app_error(AppError::from(error)),
    };

    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        match row_to_response(row) {
            Ok(item) => items.push(item),
            Err(error) => return handle_app_error(error),
        }
    }
    let total = items.len();
    (
        StatusCode::OK,
        Json(SavedFilterListResponse { items, total }),
    )
        .into_response()
}

/// Get one saved filter by id (returns 404 for foreign private filters).
#[utoipa::path(
    get,
    path = "/api/v1/inventory/saved-filters/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Saved filter id")),
    responses(
        (status = 200, description = "Saved filter detail", body = SavedFilterResponse),
        (status = 404, description = "Saved filter not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_saved_filter(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let Some(caller_id) = auth_context.user_id else {
        return handle_app_error(AppError::Auth(
            "Authentication required".to_string(),
        ));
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

    let row = match sqlx::query(
        r#"
        SELECT id, name, slug, description, object_types, visibility,
               owner_user_id, is_default, query_ast, created_at, updated_at
        FROM inventory_saved_filter
        WHERE id = $1
          AND (owner_user_id = $2 OR visibility = 'shared')
        "#,
    )
    .bind(id)
    .bind(caller_id)
    .fetch_optional(&state.db_pool)
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return handle_app_error(AppError::NotFound("Saved filter not found".into())),
        Err(error) => return handle_app_error(AppError::from(error)),
    };

    match row_to_response(&row) {
        Ok(item) => (StatusCode::OK, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Create a private or shared saved filter.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/saved-filters",
    tag = "inventory",
    request_body = SavedFilterWriteRequest,
    responses(
        (status = 201, description = "Saved filter created", body = SavedFilterResponse),
        (status = 400, description = "Validation error", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Forbidden", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 409, description = "Slug conflict", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_saved_filter(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<SavedFilterWriteRequest>,
) -> impl IntoResponse {
    let Some(caller_id) = auth_context.user_id else {
        return handle_app_error(AppError::Auth(
            "Authentication required".to_string(),
        ));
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

    let (name, slug, description, object_types, visibility, is_default, query_ast) =
        match normalize_write_request(payload) {
            Ok(v) => v,
            Err(error) => return handle_app_error(error),
        };

    if visibility == "shared"
        && let Err(error) = ensure_access(
            &state,
            &request_context,
            Action::Update,
            ResourceType::Inventory,
        )
        .await
    {
        return handle_app_error(error);
    }

    let ast_json = match serde_json::to_value(&query_ast) {
        Ok(v) => v,
        Err(error) => return handle_app_error(AppError::Validation(error.to_string())),
    };

    let row = match sqlx::query(
        r#"
        INSERT INTO inventory_saved_filter (
            name, slug, description, object_types, visibility,
            owner_user_id, is_default, query_ast
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
        RETURNING id, name, slug, description, object_types, visibility,
                  owner_user_id, is_default, query_ast, created_at, updated_at
        "#,
    )
    .bind(name)
    .bind(slug)
    .bind(description)
    .bind(object_types)
    .bind(visibility)
    .bind(caller_id)
    .bind(is_default)
    .bind(ast_json)
    .fetch_one(&state.db_pool)
    .await
    {
        Ok(row) => row,
        Err(error) => {
            return handle_app_error(piping_inventory_domain::errors::classify_sqlx_error_owned(
                error,
            ));
        }
    };

    match row_to_response(&row) {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update an existing saved filter (owner or admin for shared).
#[utoipa::path(
    put,
    path = "/api/v1/inventory/saved-filters/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Saved filter id")),
    request_body = SavedFilterWriteRequest,
    responses(
        (status = 200, description = "Saved filter updated", body = SavedFilterResponse),
        (status = 400, description = "Validation error", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Forbidden", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Saved filter not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 409, description = "Slug conflict", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_saved_filter(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<SavedFilterWriteRequest>,
) -> impl IntoResponse {
    let Some(caller_id) = auth_context.user_id else {
        return handle_app_error(AppError::Auth(
            "Authentication required".to_string(),
        ));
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
    let caller_can_manage_shared = ensure_access(
        &state,
        &request_context,
        Action::Update,
        ResourceType::Inventory,
    )
    .await
    .is_ok();

    let existing = match sqlx::query(
        "SELECT owner_user_id, visibility FROM inventory_saved_filter WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.db_pool)
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return handle_app_error(AppError::NotFound("Saved filter not found".into())),
        Err(error) => return handle_app_error(AppError::from(error)),
    };
    let owner_user_id: Uuid = match existing.try_get("owner_user_id") {
        Ok(v) => v,
        Err(e) => return handle_app_error(AppError::from(e)),
    };
    let current_visibility: String = match existing.try_get("visibility") {
        Ok(v) => v,
        Err(e) => return handle_app_error(AppError::from(e)),
    };
    if let Err(error) = can_modify_filter(
        caller_id,
        caller_can_manage_shared,
        owner_user_id,
        &current_visibility,
    ) {
        return handle_app_error(error);
    }

    let (name, slug, description, object_types, visibility, is_default, query_ast) =
        match normalize_write_request(payload) {
            Ok(v) => v,
            Err(error) => return handle_app_error(error),
        };

    if visibility == "shared"
        && let Err(error) = ensure_access(
            &state,
            &request_context,
            Action::Update,
            ResourceType::Inventory,
        )
        .await
    {
        return handle_app_error(error);
    }

    let ast_json = match serde_json::to_value(&query_ast) {
        Ok(v) => v,
        Err(error) => return handle_app_error(AppError::Validation(error.to_string())),
    };

    let row = match sqlx::query(
        r#"
        UPDATE inventory_saved_filter
        SET name = $2,
            slug = $3,
            description = $4,
            object_types = $5,
            visibility = $6,
            is_default = $7,
            query_ast = $8,
            updated_at = NOW()
        WHERE id = $1
        RETURNING id, name, slug, description, object_types, visibility,
                  owner_user_id, is_default, query_ast, created_at, updated_at
        "#,
    )
    .bind(id)
    .bind(name)
    .bind(slug)
    .bind(description)
    .bind(object_types)
    .bind(visibility)
    .bind(is_default)
    .bind(ast_json)
    .fetch_one(&state.db_pool)
    .await
    {
        Ok(row) => row,
        Err(error) => {
            return handle_app_error(piping_inventory_domain::errors::classify_sqlx_error_owned(
                error,
            ));
        }
    };

    match row_to_response(&row) {
        Ok(item) => (StatusCode::OK, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a saved filter (owner or admin for shared).
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/saved-filters/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Saved filter id")),
    responses(
        (status = 204, description = "Saved filter deleted"),
        (status = 403, description = "Forbidden", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Saved filter not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_saved_filter(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let Some(caller_id) = auth_context.user_id else {
        return handle_app_error(AppError::Auth(
            "Authentication required".to_string(),
        ));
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
    let caller_can_manage_shared = ensure_access(
        &state,
        &request_context,
        Action::Update,
        ResourceType::Inventory,
    )
    .await
    .is_ok();

    let existing = match sqlx::query(
        "SELECT owner_user_id, visibility FROM inventory_saved_filter WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.db_pool)
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return handle_app_error(AppError::NotFound("Saved filter not found".into())),
        Err(error) => return handle_app_error(AppError::from(error)),
    };
    let owner_user_id: Uuid = match existing.try_get("owner_user_id") {
        Ok(v) => v,
        Err(e) => return handle_app_error(AppError::from(e)),
    };
    let current_visibility: String = match existing.try_get("visibility") {
        Ok(v) => v,
        Err(e) => return handle_app_error(AppError::from(e)),
    };
    if let Err(error) = can_modify_filter(
        caller_id,
        caller_can_manage_shared,
        owner_user_id,
        &current_visibility,
    ) {
        return handle_app_error(error);
    }

    if let Err(error) = sqlx::query("DELETE FROM inventory_saved_filter WHERE id = $1")
        .bind(id)
        .execute(&state.db_pool)
        .await
    {
        return handle_app_error(AppError::from(error));
    }

    StatusCode::NO_CONTENT.into_response()
}

/// Validate a saved-filter query AST draft without persisting it.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/saved-filters/validate",
    tag = "inventory",
    request_body = SavedFilterQueryAst,
    responses(
        (status = 200, description = "AST validation report", body = SavedFilterValidateResponse),
        (status = "4XX", description = "Request rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn validate_saved_filter(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<SavedFilterQueryAst>,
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

    let issues = validate_query_ast(&payload);
    (
        StatusCode::OK,
        Json(SavedFilterValidateResponse {
            valid: issues.is_empty(),
            issues,
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_filter_ast_rejects_raw_sql_and_invalid_sort_order() {
        let mut filters = BTreeMap::new();
        filters.insert(
            "status; DROP TABLE dcim_device--".to_string(),
            vec!["active".to_string()],
        );
        let ast = SavedFilterQueryAst {
            search: Some("edge".to_string()),
            sort: Some("name".to_string()),
            order: Some("sideways".to_string()),
            filters,
            view: None,
        };
        let issues = validate_query_ast(&ast);
        assert!(issues.iter().any(|i| i.code == "invalid_filter_field"));
        assert!(issues.iter().any(|i| i.code == "invalid_sort_order"));
    }

    #[test]
    fn saved_filter_owner_guard_protects_private_and_shared_filters() {
        let owner = Uuid::from_u128(1);
        let other = Uuid::from_u128(2);

        assert!(can_modify_filter(owner, false, owner, "private").is_ok());
        assert!(matches!(
            can_modify_filter(other, true, owner, "private"),
            Err(AppError::NotFound(_))
        ));
        assert!(matches!(
            can_modify_filter(other, false, owner, "shared"),
            Err(AppError::Forbidden(_))
        ));
        assert!(can_modify_filter(other, true, owner, "shared").is_ok());
    }
}
