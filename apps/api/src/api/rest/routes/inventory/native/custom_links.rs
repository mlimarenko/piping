//! Inventory custom link definitions and strict fixed-origin HTTP(S) renderer
//! (PIP-393 / PIP-392).
//!
//! Security contract:
//! - Only `http` and `https` origins without userinfo, path, query or fragment.
//! - Plain-text labels only (never raw HTML); CR/LF and control characters are
//!   rejected everywhere.
//! - Template variables (`{{var}}`) forbid secret-like names, percent-encode
//!   every substituted path/query value, and re-verify the parsed final origin
//!   so template input can never change the destination origin.
//! - No server-side HTTP fetch is ever performed.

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
use url::Url;
use uuid::Uuid;

use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;

use super::super::ensure_access;

const MAX_RENDERED_URL_LEN: usize = 2048;
const MAX_QUERY_PARAMS: usize = 32;

const FORBIDDEN_VARIABLE_TOKENS: &[&str] = &[
    "secret",
    "password",
    "passwd",
    "token",
    "credential",
    "private_key",
    "api_key",
    "apikey",
    "auth",
];

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CustomLinkWriteRequest {
    pub name: String,
    #[serde(default)]
    pub slug: Option<String>,
    pub object_types: Vec<String>,
    pub label_template: String,
    pub origin: String,
    #[serde(default)]
    pub path_template: Option<String>,
    #[serde(default)]
    pub query_template: BTreeMap<String, String>,
    #[serde(default)]
    pub new_window: Option<bool>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub weight: Option<i32>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct CustomLinkListQuery {
    pub object_type: Option<String>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CustomLinkResponse {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub object_types: Vec<String>,
    pub label_template: String,
    pub origin: String,
    pub path_template: String,
    pub query_template: BTreeMap<String, String>,
    pub new_window: bool,
    pub enabled: bool,
    pub weight: i32,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CustomLinkListResponse {
    pub items: Vec<CustomLinkResponse>,
    pub total: usize,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CustomLinkPreviewRequest {
    pub label_template: String,
    pub origin: String,
    #[serde(default)]
    pub path_template: Option<String>,
    #[serde(default)]
    pub query_template: BTreeMap<String, String>,
    #[serde(default)]
    pub variables: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CustomLinkPreviewResponse {
    pub valid: bool,
    pub origin: Option<String>,
    pub label: Option<String>,
    pub url: Option<String>,
    pub missing_variables: Vec<String>,
    pub error: Option<String>,
}

fn contains_control_chars(value: &str) -> bool {
    value.chars().any(|c| c.is_control())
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

fn is_valid_object_type(value: &str) -> bool {
    let Some((app, model)) = value.split_once('.') else {
        return false;
    };
    !app.is_empty()
        && !model.is_empty()
        && app.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        && model.chars().all(|c| c.is_ascii_lowercase() || c == '_')
}

fn validate_variable_name(var: &str) -> Result<(), AppError> {
    if var.is_empty()
        || var.len() > 64
        || !var
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-'))
    {
        return Err(AppError::Validation(format!(
            "template variable `{{{{{var}}}}}` must contain lowercase letters, digits, `_`, `.`, or `-`"
        )));
    }
    for forbidden in FORBIDDEN_VARIABLE_TOKENS {
        if var.contains(forbidden) {
            return Err(AppError::Validation(format!(
                "template variable `{{{{{var}}}}}` is not allowed: secrets cannot be used in custom links"
            )));
        }
    }
    Ok(())
}

/// Validate and canonicalize a fixed HTTP(S) origin.
pub fn validate_custom_link_origin(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || contains_control_chars(trimmed) {
        return Err(AppError::Validation(
            "origin must be a valid http:// or https:// origin without control characters"
                .to_string(),
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        AppError::Validation("origin must be a valid http:// or https:// URL".to_string())
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::Validation(format!(
            "scheme `{}` is forbidden: only http and https origins are allowed",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::Validation(
            "origin must not contain userinfo (username/password)".to_string(),
        ));
    }
    if parsed.host_str().is_none() {
        return Err(AppError::Validation(
            "origin must include a host".to_string(),
        ));
    }
    if (!parsed.path().is_empty() && parsed.path() != "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(AppError::Validation(
            "origin must contain only scheme, host, and optional port".to_string(),
        ));
    }
    Ok(parsed.origin().ascii_serialization())
}

fn percent_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            other => {
                out.push('%');
                out.push_str(&format!("{other:02X}"));
            }
        }
    }
    out
}

enum TemplateEncoding {
    PlainText,
    UrlComponent,
}

fn render_template(
    template: &str,
    variables: &BTreeMap<String, String>,
    encoding: TemplateEncoding,
    missing: &mut Vec<String>,
) -> Result<String, AppError> {
    if contains_control_chars(template) {
        return Err(AppError::Validation(
            "template must not contain CR/LF or control characters".to_string(),
        ));
    }
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find("}}") else {
            return Err(AppError::Validation(
                "unclosed `{{` placeholder in template".to_string(),
            ));
        };
        let var_name = after_start[..end].trim();
        validate_variable_name(var_name)?;
        match variables.get(var_name) {
            Some(val) if !val.trim().is_empty() => {
                if contains_control_chars(val) {
                    return Err(AppError::Validation(format!(
                        "variable `{var_name}` contains control characters"
                    )));
                }
                match encoding {
                    TemplateEncoding::PlainText => out.push_str(val.trim()),
                    TemplateEncoding::UrlComponent => {
                        out.push_str(&percent_encode_component(val.trim()));
                    }
                }
            }
            _ => {
                if !missing.iter().any(|m| m == var_name) {
                    missing.push(var_name.to_string());
                }
            }
        }
        rest = &after_start[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn validate_template_placeholders(template: &str) -> Result<(), AppError> {
    let mut missing = Vec::new();
    let _ = render_template(
        template,
        &BTreeMap::new(),
        TemplateEncoding::PlainText,
        &mut missing,
    )?;
    Ok(())
}

/// Render a custom link under the strict fixed-origin HTTP(S) policy.
pub fn render_custom_link(
    origin_raw: &str,
    label_template: &str,
    path_template_raw: &str,
    query_template: &BTreeMap<String, String>,
    variables: &BTreeMap<String, String>,
) -> Result<(String, String, Option<String>, Vec<String>), AppError> {
    let origin = validate_custom_link_origin(origin_raw)?;
    let path_template = if path_template_raw.trim().is_empty() {
        "/"
    } else {
        path_template_raw.trim()
    };
    if !path_template.starts_with('/') || path_template.starts_with("//") {
        return Err(AppError::Validation(
            "path_template must start with a single `/` (protocol-relative `//` is forbidden)"
                .to_string(),
        ));
    }
    if path_template.contains('?') || path_template.contains('#') {
        return Err(AppError::Validation(
            "path_template must not contain `?` or `#`; use query_template for query parameters"
                .to_string(),
        ));
    }
    if query_template.len() > MAX_QUERY_PARAMS {
        return Err(AppError::Validation(format!(
            "query_template may have at most {MAX_QUERY_PARAMS} parameters"
        )));
    }

    let mut missing = Vec::new();
    let label = render_template(
        label_template.trim(),
        variables,
        TemplateEncoding::PlainText,
        &mut missing,
    )?;
    let rendered_path = render_template(
        path_template,
        variables,
        TemplateEncoding::UrlComponent,
        &mut missing,
    )?;
    if rendered_path.starts_with("//") {
        return Err(AppError::Validation(
            "rendered path must not start with `//`".to_string(),
        ));
    }

    let mut query_pairs = Vec::with_capacity(query_template.len());
    for (k, v_tpl) in query_template {
        if k.trim().is_empty() || contains_control_chars(k) {
            return Err(AppError::Validation(
                "query_template keys must be non-empty without control characters".to_string(),
            ));
        }
        let val = render_template(
            v_tpl,
            variables,
            TemplateEncoding::UrlComponent,
            &mut missing,
        )?;
        query_pairs.push(format!("{}={val}", percent_encode_component(k.trim())));
    }

    if !missing.is_empty() {
        return Ok((origin, label, None, missing));
    }

    let mut full = format!("{origin}{rendered_path}");
    if !query_pairs.is_empty() {
        full.push('?');
        full.push_str(&query_pairs.join("&"));
    }
    if full.len() > MAX_RENDERED_URL_LEN {
        return Err(AppError::Validation(format!(
            "rendered URL exceeds {MAX_RENDERED_URL_LEN} characters"
        )));
    }

    let parsed = Url::parse(&full)
        .map_err(|_| AppError::Validation("rendered URL is not a valid HTTP(S) URL".to_string()))?;
    if parsed.origin().ascii_serialization() != origin {
        return Err(AppError::Validation(
            "rendered URL attempted to change the configured origin".to_string(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::Validation(
            "rendered URL must not contain userinfo".to_string(),
        ));
    }

    Ok((origin, label, Some(parsed.to_string()), missing))
}

fn row_to_response(row: &sqlx::postgres::PgRow) -> Result<CustomLinkResponse, AppError> {
    let raw_query: serde_json::Value = row.try_get("query_template")?;
    let query_template: BTreeMap<String, String> =
        serde_json::from_value(raw_query).unwrap_or_default();
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
    Ok(CustomLinkResponse {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        slug: row.try_get("slug")?,
        object_types: row.try_get("object_types")?,
        label_template: row.try_get("label_template")?,
        origin: row.try_get("origin")?,
        path_template: row.try_get("path_template")?,
        query_template,
        new_window: row.try_get("new_window")?,
        enabled: row.try_get("enabled")?,
        weight: row.try_get("weight")?,
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

fn normalize_write(
    payload: CustomLinkWriteRequest,
) -> Result<
    (
        String,
        String,
        Vec<String>,
        String,
        String,
        String,
        BTreeMap<String, String>,
        bool,
        bool,
        i32,
    ),
    AppError,
> {
    let name = payload.name.trim().to_string();
    if name.is_empty() || name.len() > 120 || contains_control_chars(&name) {
        return Err(AppError::Validation(
            "name must be 1..120 printable characters".to_string(),
        ));
    }
    let slug = normalize_slug(payload.slug.as_deref().unwrap_or(&name));
    if slug.is_empty() || slug.len() > 120 {
        return Err(AppError::Validation(
            "slug must contain letters or digits".to_string(),
        ));
    }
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
    let label_template = payload.label_template.trim().to_string();
    if label_template.is_empty() || label_template.len() > 120 {
        return Err(AppError::Validation(
            "label_template must be between 1 and 120 characters".to_string(),
        ));
    }
    validate_template_placeholders(&label_template)?;

    let origin = validate_custom_link_origin(&payload.origin)?;
    let path_template = payload
        .path_template
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("/")
        .to_string();
    if !path_template.starts_with('/')
        || path_template.starts_with("//")
        || path_template.contains('?')
        || path_template.contains('#')
        || path_template.len() > 1024
    {
        return Err(AppError::Validation(
            "path_template must start with a single `/` and contain no `?` or `#`".to_string(),
        ));
    }
    validate_template_placeholders(&path_template)?;

    if payload.query_template.len() > MAX_QUERY_PARAMS {
        return Err(AppError::Validation(format!(
            "query_template may have at most {MAX_QUERY_PARAMS} parameters"
        )));
    }
    for (k, v) in &payload.query_template {
        if k.trim().is_empty() || contains_control_chars(k) {
            return Err(AppError::Validation(
                "query_template keys must be non-empty printable strings".to_string(),
            ));
        }
        validate_template_placeholders(v)?;
    }

    Ok((
        name,
        slug,
        object_types,
        label_template,
        origin,
        path_template,
        payload.query_template,
        payload.new_window.unwrap_or(true),
        payload.enabled.unwrap_or(true),
        payload.weight.unwrap_or(100),
    ))
}

/// List inventory custom link definitions.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/custom-links",
    tag = "inventory",
    params(CustomLinkListQuery),
    responses(
        (status = 200, description = "Custom link definitions", body = CustomLinkListResponse),
        (status = "4XX", description = "Request rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_custom_links(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<CustomLinkListQuery>,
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

    let object_type = query
        .object_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let rows = match sqlx::query(
        r#"
        SELECT id, name, slug, object_types, label_template, origin,
               path_template, query_template, new_window, enabled, weight,
               created_at, updated_at
        FROM inventory_custom_link
        WHERE ($1::text IS NULL OR $1 = ANY(object_types))
          AND ($2::boolean IS NULL OR enabled = $2)
        ORDER BY weight ASC, name ASC, id ASC
        "#,
    )
    .bind(object_type)
    .bind(query.enabled)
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
        Json(CustomLinkListResponse { items, total }),
    )
        .into_response()
}

/// Create a custom link definition.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/custom-links",
    tag = "inventory",
    request_body = CustomLinkWriteRequest,
    responses(
        (status = 201, description = "Custom link created", body = CustomLinkResponse),
        (status = 400, description = "Validation error", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 409, description = "Slug conflict", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_custom_link(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CustomLinkWriteRequest>,
) -> impl IntoResponse {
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

    let (
        name,
        slug,
        object_types,
        label_template,
        origin,
        path_template,
        query_template,
        new_window,
        enabled,
        weight,
    ) = match normalize_write(payload) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let query_json = match serde_json::to_value(&query_template) {
        Ok(v) => v,
        Err(error) => return handle_app_error(AppError::Validation(error.to_string())),
    };

    let row = match sqlx::query(
        r#"
        INSERT INTO inventory_custom_link (
            name, slug, object_types, label_template, origin,
            path_template, query_template, new_window, enabled, weight
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
        RETURNING id, name, slug, object_types, label_template, origin,
                  path_template, query_template, new_window, enabled, weight,
                  created_at, updated_at
        "#,
    )
    .bind(name)
    .bind(slug)
    .bind(object_types)
    .bind(label_template)
    .bind(origin)
    .bind(path_template)
    .bind(query_json)
    .bind(new_window)
    .bind(enabled)
    .bind(weight)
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

/// Update a custom link definition.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/custom-links/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Custom link id")),
    request_body = CustomLinkWriteRequest,
    responses(
        (status = 200, description = "Custom link updated", body = CustomLinkResponse),
        (status = 400, description = "Validation error", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Custom link not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_custom_link(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<CustomLinkWriteRequest>,
) -> impl IntoResponse {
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

    let (
        name,
        slug,
        object_types,
        label_template,
        origin,
        path_template,
        query_template,
        new_window,
        enabled,
        weight,
    ) = match normalize_write(payload) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let query_json = match serde_json::to_value(&query_template) {
        Ok(v) => v,
        Err(error) => return handle_app_error(AppError::Validation(error.to_string())),
    };

    let row = match sqlx::query(
        r#"
        UPDATE inventory_custom_link
        SET name = $2,
            slug = $3,
            object_types = $4,
            label_template = $5,
            origin = $6,
            path_template = $7,
            query_template = $8,
            new_window = $9,
            enabled = $10,
            weight = $11,
            updated_at = NOW()
        WHERE id = $1
        RETURNING id, name, slug, object_types, label_template, origin,
                  path_template, query_template, new_window, enabled, weight,
                  created_at, updated_at
        "#,
    )
    .bind(id)
    .bind(name)
    .bind(slug)
    .bind(object_types)
    .bind(label_template)
    .bind(origin)
    .bind(path_template)
    .bind(query_json)
    .bind(new_window)
    .bind(enabled)
    .bind(weight)
    .fetch_optional(&state.db_pool)
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return handle_app_error(AppError::NotFound("Custom link not found".into())),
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

/// Delete a custom link definition.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/custom-links/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Custom link id")),
    responses(
        (status = 204, description = "Custom link deleted"),
        (status = 404, description = "Custom link not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_custom_link(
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
        Action::Update,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }

    let result = match sqlx::query("DELETE FROM inventory_custom_link WHERE id = $1")
        .bind(id)
        .execute(&state.db_pool)
        .await
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(AppError::from(error)),
    };
    if result.rows_affected() == 0 {
        return handle_app_error(AppError::NotFound("Custom link not found".into()));
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Preview rendering of a custom link without saving or fetching externally.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/custom-links/preview",
    tag = "inventory",
    request_body = CustomLinkPreviewRequest,
    responses(
        (status = 200, description = "Preview result", body = CustomLinkPreviewResponse),
        (status = "4XX", description = "Request rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn preview_custom_link(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CustomLinkPreviewRequest>,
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

    let path_template = payload.path_template.as_deref().unwrap_or("/");
    match render_custom_link(
        &payload.origin,
        &payload.label_template,
        path_template,
        &payload.query_template,
        &payload.variables,
    ) {
        Ok((origin, label, url, missing_variables)) => (
            StatusCode::OK,
            Json(CustomLinkPreviewResponse {
                valid: url.is_some(),
                origin: Some(origin),
                label: Some(label),
                url,
                missing_variables,
                error: None,
            }),
        )
            .into_response(),
        Err(error) => (
            StatusCode::OK,
            Json(CustomLinkPreviewResponse {
                valid: false,
                origin: None,
                label: None,
                url: None,
                missing_variables: Vec::new(),
                error: Some(error.to_string()),
            }),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_link_renderer_blocks_dangerous_schemes_userinfo_crlf_and_secret_vars() {
        for bad_origin in [
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "file:///etc/passwd",
            "https://user:pass@ops.example.com",
            "https://ops.example.com/extra-path",
            "https://ops.example.com\r\nX-Injected: 1",
        ] {
            assert!(
                validate_custom_link_origin(bad_origin).is_err(),
                "origin `{bad_origin}` must be rejected"
            );
        }

        // Secret-like variable names must be rejected.
        let mut vars = BTreeMap::new();
        vars.insert("api_token".to_string(), "topsecret".to_string());
        assert!(
            render_custom_link(
                "https://ops.example.com",
                "Open {{api_token}}",
                "/hosts/{{name}}",
                &BTreeMap::new(),
                &vars,
            )
            .is_err()
        );
    }

    #[test]
    fn custom_link_renderer_percent_encodes_values_preserves_origin_and_reports_missing_vars() {
        let mut query = BTreeMap::new();
        query.insert("host".to_string(), "{{name}}".to_string());
        let mut vars = BTreeMap::new();
        // Attempt origin spoofing & query/fragment injection through variable value
        vars.insert("name".to_string(), "@evil.com/../../?a=1#frag".to_string());

        let (origin, label, url, missing) = render_custom_link(
            "https://grafana.example.com",
            "Grafana {{name}}",
            "/d/hosts/{{name}}",
            &query,
            &vars,
        )
        .expect("safe percent-encoded render");
        assert_eq!(origin, "https://grafana.example.com");
        assert!(missing.is_empty());
        assert_eq!(label, "Grafana @evil.com/../../?a=1#frag");
        let rendered = url.expect("rendered url");
        assert!(rendered.starts_with("https://grafana.example.com/d/hosts/%40evil.com"));
        assert!(!rendered.contains("#frag"));

        // Missing variable yields url: None + explicit missing_variables list
        let (_, _, missing_url, missing_vars) = render_custom_link(
            "https://grafana.example.com",
            "Serial {{serial}}",
            "/assets/{{serial}}",
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .expect("missing var report");
        assert!(missing_url.is_none());
        assert_eq!(missing_vars, vec!["serial".to_string()]);
    }
}
