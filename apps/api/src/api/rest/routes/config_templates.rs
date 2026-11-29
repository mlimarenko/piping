//! Config template CRUD, bounded preview, and Device/VM rendered configuration
//! (`PIP-374`, `PIP-373`).

use std::collections::BTreeMap;

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::permission_helpers::ensure_access;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};
use piping_inventory_domain::shared::template_renderer::{
    RenderedTemplateOutput, TemplateOutputPolicy, TemplateRenderLimits, render_bounded_template,
    validate_template_syntax,
};

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ConfigTemplateEntry {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub template_code: String,
    pub mime_type: String,
    pub file_extension: String,
    pub output_policy: String,
    pub environment_params: Value,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ConfigTemplateListResponse {
    pub items: Vec<ConfigTemplateEntry>,
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct ConfigTemplatePayload {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub template_code: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_extension: Option<String>,
    #[serde(default)]
    pub output_policy: Option<String>,
    #[serde(default)]
    pub environment_params: Option<Value>,
    #[serde(default)]
    pub expected_revision: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct ConfigTemplatePreviewRequest {
    pub template_code: String,
    pub context: Value,
    #[serde(default)]
    pub output_policy: Option<String>,
    #[serde(default)]
    pub includes: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct HostRenderedConfigResponse {
    pub host_kind: String,
    pub host_id: Uuid,
    pub host_name: String,
    pub status: String,
    pub source: Option<String>,
    pub template_id: Option<Uuid>,
    pub template_name: Option<String>,
    pub template_revision: Option<i64>,
    pub mime_type: Option<String>,
    pub filename: Option<String>,
    pub rendered: Option<String>,
    pub sha256: Option<String>,
    pub bytes: Option<usize>,
}

fn map_template_row(row: &sqlx::postgres::PgRow) -> Result<ConfigTemplateEntry, AppError> {
    let created_at: chrono::DateTime<chrono::Utc> = row
        .try_get("created_at")
        .map_err(|e| AppError::Database(format!("config_template.created_at: {e}")))?;
    let updated_at: chrono::DateTime<chrono::Utc> = row
        .try_get("updated_at")
        .map_err(|e| AppError::Database(format!("config_template.updated_at: {e}")))?;
    Ok(ConfigTemplateEntry {
        id: row
            .try_get("id")
            .map_err(|e| AppError::Database(format!("config_template.id: {e}")))?,
        name: row
            .try_get("name")
            .map_err(|e| AppError::Database(format!("config_template.name: {e}")))?,
        description: row
            .try_get("description")
            .map_err(|e| AppError::Database(format!("config_template.description: {e}")))?,
        template_code: row
            .try_get("template_code")
            .map_err(|e| AppError::Database(format!("config_template.template_code: {e}")))?,
        mime_type: row
            .try_get("mime_type")
            .map_err(|e| AppError::Database(format!("config_template.mime_type: {e}")))?,
        file_extension: row
            .try_get("file_extension")
            .map_err(|e| AppError::Database(format!("config_template.file_extension: {e}")))?,
        output_policy: row
            .try_get("output_policy")
            .map_err(|e| AppError::Database(format!("config_template.output_policy: {e}")))?,
        environment_params: row
            .try_get("environment_params")
            .map_err(|e| AppError::Database(format!("config_template.environment_params: {e}")))?,
        revision: row
            .try_get("revision")
            .map_err(|e| AppError::Database(format!("config_template.revision: {e}")))?,
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

fn safe_filename(host_name: &str, ext: &str) -> String {
    let base: String = host_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed_base = base.trim_matches('.');
    let stem = if trimmed_base.is_empty() {
        "config"
    } else {
        trimmed_base
    };
    let clean_ext: String = ext
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if clean_ext.is_empty() {
        format!("{stem}.txt")
    } else {
        format!("{stem}.{clean_ext}")
    }
}

/// List config templates.
#[utoipa::path(
    get,
    path = "/api/v1/config-templates",
    tag = "config-templates",
    responses(
        (status = 200, description = "Config templates listed", body = ConfigTemplateListResponse),
    ),
)]
pub async fn list_config_templates(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::ConfigContext,
    )
    .await
    {
        return handle_app_error(error);
    }
    let rows = match sqlx::query(
        "SELECT id, name, description, template_code, mime_type, file_extension, \
                output_policy, environment_params, revision, created_at, updated_at \
           FROM config_template ORDER BY name ASC, id ASC",
    )
    .fetch_all(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(rows) => rows,
        Err(error) => return handle_app_error(error),
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        match map_template_row(row) {
            Ok(item) => items.push(item),
            Err(error) => return handle_app_error(error),
        }
    }
    let total = items.len() as i64;
    (StatusCode::OK, Json(ConfigTemplateListResponse { items, total })).into_response()
}

/// Get one config template.
#[utoipa::path(
    get,
    path = "/api/v1/config-templates/{id}",
    tag = "config-templates",
    params(("id" = Uuid, Path, description = "Config template id")),
    responses(
        (status = 200, description = "Config template", body = ConfigTemplateEntry),
    ),
)]
pub async fn get_config_template(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::ConfigContext,
    )
    .await
    {
        return handle_app_error(error);
    }
    let row = match sqlx::query(
        "SELECT id, name, description, template_code, mime_type, file_extension, \
                output_policy, environment_params, revision, created_at, updated_at \
           FROM config_template WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            return handle_app_error(AppError::NotFound("Config template not found".to_string()));
        }
        Err(error) => return handle_app_error(error),
    };
    match map_template_row(&row) {
        Ok(item) => (StatusCode::OK, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Create a config template after syntax validation via the shared bounded renderer.
#[utoipa::path(
    post,
    path = "/api/v1/config-templates",
    tag = "config-templates",
    request_body = ConfigTemplatePayload,
    responses(
        (status = 201, description = "Config template created", body = ConfigTemplateEntry),
    ),
)]
pub async fn create_config_template(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ConfigTemplatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Create,
        ResourceType::ConfigContext,
    )
    .await
    {
        return handle_app_error(error);
    }
    let name = payload.name.trim();
    if name.is_empty() || name.len() > 100 {
        return handle_app_error(AppError::Validation(
            "name must be between 1 and 100 characters".to_string(),
        ));
    }
    let policy = match TemplateOutputPolicy::parse(payload.output_policy.as_deref().unwrap_or("text")) {
        Ok(p) => p,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = validate_template_syntax(&payload.template_code, TemplateRenderLimits::default()) {
        return handle_app_error(error);
    }
    let mime_type = payload
        .mime_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| policy.default_mime_type())
        .to_string();
    let row = match sqlx::query(
        "INSERT INTO config_template ( \
             id, name, description, template_code, mime_type, file_extension, output_policy, environment_params \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         RETURNING id, name, description, template_code, mime_type, file_extension, \
                   output_policy, environment_params, revision, created_at, updated_at",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(payload.description.unwrap_or_default().trim().to_string())
    .bind(&payload.template_code)
    .bind(mime_type)
    .bind(payload.file_extension.unwrap_or_default().trim().to_string())
    .bind(policy.as_str())
    .bind(payload.environment_params.unwrap_or_else(|| json!({})))
    .fetch_one(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(row) => row,
        Err(error) => return handle_app_error(error),
    };
    match map_template_row(&row) {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a config template with optional CAS `expected_revision` and syntax validation.
#[utoipa::path(
    patch,
    path = "/api/v1/config-templates/{id}",
    tag = "config-templates",
    params(("id" = Uuid, Path, description = "Config template id")),
    request_body = ConfigTemplatePayload,
    responses(
        (status = 200, description = "Config template updated", body = ConfigTemplateEntry),
    ),
)]
pub async fn update_config_template(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<ConfigTemplatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Update,
        ResourceType::ConfigContext,
    )
    .await
    {
        return handle_app_error(error);
    }
    let name = payload.name.trim();
    if name.is_empty() || name.len() > 100 {
        return handle_app_error(AppError::Validation(
            "name must be between 1 and 100 characters".to_string(),
        ));
    }
    let policy = match TemplateOutputPolicy::parse(payload.output_policy.as_deref().unwrap_or("text")) {
        Ok(p) => p,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = validate_template_syntax(&payload.template_code, TemplateRenderLimits::default()) {
        return handle_app_error(error);
    }
    let mut tx = match state.db_pool.begin().await.map_err(classify_sqlx_error_owned) {
        Ok(tx) => tx,
        Err(error) => return handle_app_error(error),
    };
    let current_rev: Option<i64> = match sqlx::query_scalar(
        "SELECT revision FROM config_template WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let Some(current_rev) = current_rev else {
        return handle_app_error(AppError::NotFound("Config template not found".to_string()));
    };
    if let Some(expected) = payload.expected_revision
        && expected != current_rev
    {
        return handle_app_error(AppError::Conflict(format!(
            "config template revision mismatch: expected {expected}, current {current_rev}"
        )));
    }
    let mime_type = payload
        .mime_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| policy.default_mime_type())
        .to_string();
    let row = match sqlx::query(
        "UPDATE config_template \
            SET name = $2, description = $3, template_code = $4, mime_type = $5, \
                file_extension = $6, output_policy = $7, environment_params = $8, \
                revision = revision + 1, updated_at = now() \
          WHERE id = $1 \
      RETURNING id, name, description, template_code, mime_type, file_extension, \
                output_policy, environment_params, revision, created_at, updated_at",
    )
    .bind(id)
    .bind(name)
    .bind(payload.description.unwrap_or_default().trim().to_string())
    .bind(&payload.template_code)
    .bind(mime_type)
    .bind(payload.file_extension.unwrap_or_default().trim().to_string())
    .bind(policy.as_str())
    .bind(payload.environment_params.unwrap_or_else(|| json!({})))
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
    match map_template_row(&row) {
        Ok(item) => (StatusCode::OK, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a config template. Rejects deletion with 409 Conflict if still referenced
/// by any device, device role, platform, or virtual machine (`PIP-373`).
#[utoipa::path(
    delete,
    path = "/api/v1/config-templates/{id}",
    tag = "config-templates",
    params(("id" = Uuid, Path, description = "Config template id")),
    responses(
        (status = 204, description = "Config template deleted"),
    ),
)]
pub async fn delete_config_template(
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
        ResourceType::ConfigContext,
    )
    .await
    {
        return handle_app_error(error);
    }
    let ref_count: i64 = match sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM dcim_device WHERE config_template_id = $1) \
              + (SELECT COUNT(*) FROM dcim_devicerole WHERE config_template_id = $1) \
              + (SELECT COUNT(*) FROM dcim_platform WHERE config_template_id = $1) \
              + (SELECT COUNT(*) FROM virtualization_virtualmachine WHERE config_template_id = $1)",
    )
    .bind(id)
    .fetch_one(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(c) => c,
        Err(error) => return handle_app_error(error),
    };
    if ref_count > 0 {
        return handle_app_error(AppError::Conflict(format!(
            "cannot delete config template {id}: still referenced by {ref_count} inventory object(s)"
        )));
    }
    let result = match sqlx::query("DELETE FROM config_template WHERE id = $1")
        .bind(id)
        .execute(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(res) => res,
        Err(error) => return handle_app_error(error),
    };
    if result.rows_affected() == 0 {
        return handle_app_error(AppError::NotFound("Config template not found".to_string()));
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Preview rendering a template with sample JSON context via the shared bounded renderer.
#[utoipa::path(
    post,
    path = "/api/v1/config-templates/render-preview",
    tag = "config-templates",
    request_body = ConfigTemplatePreviewRequest,
    responses(
        (status = 200, description = "Template rendered", body = RenderedTemplateOutput),
    ),
)]
pub async fn preview_config_template(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ConfigTemplatePreviewRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::ConfigContext,
    )
    .await
    {
        return handle_app_error(error);
    }
    let policy = match TemplateOutputPolicy::parse(payload.output_policy.as_deref().unwrap_or("text")) {
        Ok(p) => p,
        Err(error) => return handle_app_error(error),
    };
    let includes = payload.includes.unwrap_or_default();
    match render_bounded_template(
        &payload.template_code,
        &payload.context,
        policy,
        &includes,
        TemplateRenderLimits::default(),
    ) {
        Ok(rendered) => (StatusCode::OK, Json(rendered)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Resolve effective template via explicit hierarchy `direct > role > platform`
/// without silent fallback when an assigned reference is broken/missing (`PIP-373`).
async fn render_host_config_inner(
    state: &AppState,
    host_kind: &str,
    host_id: Uuid,
) -> Result<HostRenderedConfigResponse, AppError> {
    let (host_name, direct_tpl, role_tpl, platform_tpl, rendered_ctx) = if host_kind == "device" {
        let row = sqlx::query(
            "SELECT d.name, d.local_context_data, d.config_template_id AS direct_tpl, \
                    r.config_template_id AS role_tpl, p.config_template_id AS platform_tpl \
               FROM dcim_device d \
               LEFT JOIN dcim_devicerole r ON r.id = d.role_id \
               LEFT JOIN dcim_platform p ON p.id = d.platform_id \
              WHERE d.id = $1",
        )
        .bind(host_id)
        .fetch_optional(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)?
        .ok_or_else(|| AppError::NotFound("Device not found".to_string()))?;
        let local_ctx: Option<Value> = row.try_get("local_context_data")?;
        let ctx = state
            .services
            .config_queries
            .render_config_context("device", host_id, local_ctx)
            .await?;
        (
            row.try_get::<String, _>("name")?,
            row.try_get::<Option<Uuid>, _>("direct_tpl")?,
            row.try_get::<Option<Uuid>, _>("role_tpl")?,
            row.try_get::<Option<Uuid>, _>("platform_tpl")?,
            ctx.rendered,
        )
    } else {
        let row = sqlx::query(
            "SELECT vm.name, vm.local_context_data, vm.config_template_id AS direct_tpl, \
                    r.config_template_id AS role_tpl, p.config_template_id AS platform_tpl \
               FROM virtualization_virtualmachine vm \
               LEFT JOIN dcim_devicerole r ON r.id = vm.role_id \
               LEFT JOIN dcim_platform p ON p.id = vm.platform_id \
              WHERE vm.id = $1",
        )
        .bind(host_id)
        .fetch_optional(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)?
        .ok_or_else(|| AppError::NotFound("Virtual machine not found".to_string()))?;
        let local_ctx: Option<Value> = row.try_get("local_context_data")?;
        let ctx = state
            .services
            .config_queries
            .render_config_context("vm", host_id, local_ctx)
            .await?;
        (
            row.try_get::<String, _>("name")?,
            row.try_get::<Option<Uuid>, _>("direct_tpl")?,
            row.try_get::<Option<Uuid>, _>("role_tpl")?,
            row.try_get::<Option<Uuid>, _>("platform_tpl")?,
            ctx.rendered,
        )
    };

    let selected = if let Some(id) = direct_tpl {
        Some(("direct", id))
    } else if let Some(id) = role_tpl {
        Some(("role", id))
    } else {
        platform_tpl.map(|id| ("platform", id))
    };

    let Some((source, template_id)) = selected else {
        return Ok(HostRenderedConfigResponse {
            host_kind: host_kind.to_string(),
            host_id,
            host_name,
            status: "unassigned".to_string(),
            source: None,
            template_id: None,
            template_name: None,
            template_revision: None,
            mime_type: None,
            filename: None,
            rendered: None,
            sha256: None,
            bytes: None,
        });
    };

    // Fail closed if the resolved template reference is broken — never silently fall back.
    let tpl_row = sqlx::query(
        "SELECT id, name, description, template_code, mime_type, file_extension, \
                output_policy, environment_params, revision, created_at, updated_at \
           FROM config_template WHERE id = $1",
    )
    .bind(template_id)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)?
    .ok_or_else(|| {
        AppError::Validation(format!(
            "assigned {source} config_template_id {template_id} does not exist"
        ))
    })?;
    let tpl = map_template_row(&tpl_row)?;
    let policy = TemplateOutputPolicy::parse(&tpl.output_policy)?;
    let render_context = json!({
        "host": {
            "id": host_id,
            "kind": host_kind,
            "name": host_name,
        },
        "context": rendered_ctx,
    });
    let output = render_bounded_template(
        &tpl.template_code,
        &render_context,
        policy,
        &BTreeMap::new(),
        TemplateRenderLimits::default(),
    )?;

    Ok(HostRenderedConfigResponse {
        host_kind: host_kind.to_string(),
        host_id,
        host_name: host_name.clone(),
        status: "rendered".to_string(),
        source: Some(source.to_string()),
        template_id: Some(tpl.id),
        template_name: Some(tpl.name),
        template_revision: Some(tpl.revision),
        mime_type: Some(tpl.mime_type),
        filename: Some(safe_filename(&host_name, &tpl.file_extension)),
        rendered: Some(output.rendered),
        sha256: Some(output.sha256),
        bytes: Some(output.bytes),
    })
}

/// Render effective configuration for a Device (`direct > role > platform`).
#[utoipa::path(
    get,
    path = "/api/v1/inventory/devices/{id}/rendered-config",
    tag = "config-templates",
    params(("id" = Uuid, Path, description = "Device id")),
    responses(
        (status = 200, description = "Rendered device configuration", body = HostRenderedConfigResponse),
    ),
)]
pub async fn render_device_config(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Read, ResourceType::Inventory).await {
        return handle_app_error(error);
    }
    match render_host_config_inner(&state, "device", id).await {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Render effective configuration for a Virtual Machine (`direct > role > platform`).
#[utoipa::path(
    get,
    path = "/api/v1/inventory/virtual-machines/{id}/rendered-config",
    tag = "config-templates",
    params(("id" = Uuid, Path, description = "Virtual Machine id")),
    responses(
        (status = 200, description = "Rendered VM configuration", body = HostRenderedConfigResponse),
    ),
)]
pub async fn render_vm_config(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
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
    match render_host_config_inner(&state, "virtual_machine", id).await {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

// ============================================================================
// Export Templates (PIP-384) — reuses the same bounded MiniJinja renderer
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExportTemplateEntry {
    pub id: Uuid,
    pub name: String,
    pub object_type: String,
    pub description: String,
    pub template_code: String,
    pub mime_type: String,
    pub file_extension: String,
    pub output_policy: String,
    pub as_attachment: bool,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ExportTemplateListResponse {
    pub items: Vec<ExportTemplateEntry>,
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct ExportTemplatePayload {
    pub name: String,
    pub object_type: String,
    #[serde(default)]
    pub description: Option<String>,
    pub template_code: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_extension: Option<String>,
    #[serde(default)]
    pub output_policy: Option<String>,
    #[serde(default)]
    pub as_attachment: Option<bool>,
    #[serde(default)]
    pub expected_revision: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct ExportTemplateRenderRequest {
    pub items: Vec<Value>,
    #[serde(default)]
    pub filename_stem: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ExportTemplateRenderResponse {
    pub template_id: Uuid,
    pub template_name: String,
    pub template_revision: i64,
    pub mime_type: String,
    pub filename: String,
    pub as_attachment: bool,
    pub rendered: String,
    pub sha256: String,
    pub bytes: usize,
}

fn validate_safe_export_mime_type(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("html")
        || lower.contains("svg")
        || lower.contains("javascript")
        || lower.contains("ecmascript")
    {
        return Err(AppError::Validation(
            "raw HTML, SVG, and script MIME types are forbidden for export templates".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

fn map_export_template_row(row: &sqlx::postgres::PgRow) -> Result<ExportTemplateEntry, AppError> {
    let created_at: chrono::DateTime<chrono::Utc> = row
        .try_get("created_at")
        .map_err(|e| AppError::Database(format!("export_template.created_at: {e}")))?;
    let updated_at: chrono::DateTime<chrono::Utc> = row
        .try_get("updated_at")
        .map_err(|e| AppError::Database(format!("export_template.updated_at: {e}")))?;
    Ok(ExportTemplateEntry {
        id: row
            .try_get("id")
            .map_err(|e| AppError::Database(format!("export_template.id: {e}")))?,
        name: row
            .try_get("name")
            .map_err(|e| AppError::Database(format!("export_template.name: {e}")))?,
        object_type: row
            .try_get("object_type")
            .map_err(|e| AppError::Database(format!("export_template.object_type: {e}")))?,
        description: row
            .try_get("description")
            .map_err(|e| AppError::Database(format!("export_template.description: {e}")))?,
        template_code: row
            .try_get("template_code")
            .map_err(|e| AppError::Database(format!("export_template.template_code: {e}")))?,
        mime_type: row
            .try_get("mime_type")
            .map_err(|e| AppError::Database(format!("export_template.mime_type: {e}")))?,
        file_extension: row
            .try_get("file_extension")
            .map_err(|e| AppError::Database(format!("export_template.file_extension: {e}")))?,
        output_policy: row
            .try_get("output_policy")
            .map_err(|e| AppError::Database(format!("export_template.output_policy: {e}")))?,
        as_attachment: row
            .try_get("as_attachment")
            .map_err(|e| AppError::Database(format!("export_template.as_attachment: {e}")))?,
        revision: row
            .try_get("revision")
            .map_err(|e| AppError::Database(format!("export_template.revision: {e}")))?,
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

/// List export templates.
#[utoipa::path(
    get,
    path = "/api/v1/export-templates",
    tag = "config-templates",
    responses(
        (status = 200, description = "Export templates listed", body = ExportTemplateListResponse),
    ),
)]
pub async fn list_export_templates(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Read, ResourceType::Inventory).await {
        return handle_app_error(error);
    }
    let rows = match sqlx::query(
        "SELECT id, name, object_type, description, template_code, mime_type, \
                file_extension, output_policy, as_attachment, revision, created_at, updated_at \
           FROM export_template ORDER BY name ASC, id ASC",
    )
    .fetch_all(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(rows) => rows,
        Err(error) => return handle_app_error(error),
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        match map_export_template_row(row) {
            Ok(item) => items.push(item),
            Err(error) => return handle_app_error(error),
        }
    }
    let total = items.len() as i64;
    (StatusCode::OK, Json(ExportTemplateListResponse { items, total })).into_response()
}

/// Create an export template validated by the shared bounded renderer.
#[utoipa::path(
    post,
    path = "/api/v1/export-templates",
    tag = "config-templates",
    request_body = ExportTemplatePayload,
    responses(
        (status = 201, description = "Export template created", body = ExportTemplateEntry),
    ),
)]
pub async fn create_export_template(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ExportTemplatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Create, ResourceType::Inventory).await {
        return handle_app_error(error);
    }
    let name = payload.name.trim();
    let object_type = payload.object_type.trim();
    if name.is_empty() || name.len() > 100 || object_type.is_empty() || object_type.len() > 100 {
        return handle_app_error(AppError::Validation(
            "name and object_type must be between 1 and 100 characters".to_string(),
        ));
    }
    let policy = match TemplateOutputPolicy::parse(payload.output_policy.as_deref().unwrap_or("text")) {
        Ok(p) => p,
        Err(error) => return handle_app_error(error),
    };
    let raw_mime = payload
        .mime_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| policy.default_mime_type());
    let mime_type = match validate_safe_export_mime_type(raw_mime) {
        Ok(m) => m,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = validate_template_syntax(&payload.template_code, TemplateRenderLimits::default()) {
        return handle_app_error(error);
    }
    let row = match sqlx::query(
        "INSERT INTO export_template ( \
             id, name, object_type, description, template_code, mime_type, \
             file_extension, output_policy, as_attachment \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
         RETURNING id, name, object_type, description, template_code, mime_type, \
                   file_extension, output_policy, as_attachment, revision, created_at, updated_at",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(object_type)
    .bind(payload.description.unwrap_or_default().trim().to_string())
    .bind(&payload.template_code)
    .bind(mime_type)
    .bind(payload.file_extension.unwrap_or_else(|| "txt".to_string()).trim().to_string())
    .bind(policy.as_str())
    .bind(payload.as_attachment.unwrap_or(true))
    .fetch_one(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(row) => row,
        Err(error) => return handle_app_error(error),
    };
    match map_export_template_row(&row) {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete an export template.
#[utoipa::path(
    delete,
    path = "/api/v1/export-templates/{id}",
    tag = "config-templates",
    params(("id" = Uuid, Path, description = "Export template id")),
    responses(
        (status = 204, description = "Export template deleted"),
    ),
)]
pub async fn delete_export_template(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Delete, ResourceType::Inventory).await {
        return handle_app_error(error);
    }
    let result = match sqlx::query("DELETE FROM export_template WHERE id = $1")
        .bind(id)
        .execute(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(res) => res,
        Err(error) => return handle_app_error(error),
    };
    if result.rows_affected() == 0 {
        return handle_app_error(AppError::NotFound("Export template not found".to_string()));
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Render an export template over a caller-supplied selection of items with
/// deterministic bytes, SHA-256 digest, safe attachment filename, and output policy.
#[utoipa::path(
    post,
    path = "/api/v1/export-templates/{id}/render",
    tag = "config-templates",
    params(("id" = Uuid, Path, description = "Export template id")),
    request_body = ExportTemplateRenderRequest,
    responses(
        (status = 200, description = "Export template rendered", body = ExportTemplateRenderResponse),
    ),
)]
pub async fn render_export_template(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<ExportTemplateRenderRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Read, ResourceType::Inventory).await {
        return handle_app_error(error);
    }
    let row = match sqlx::query(
        "SELECT id, name, object_type, description, template_code, mime_type, \
                file_extension, output_policy, as_attachment, revision, created_at, updated_at \
           FROM export_template WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            return handle_app_error(AppError::NotFound("Export template not found".to_string()));
        }
        Err(error) => return handle_app_error(error),
    };
    let tpl = match map_export_template_row(&row) {
        Ok(t) => t,
        Err(error) => return handle_app_error(error),
    };
    let policy = match TemplateOutputPolicy::parse(&tpl.output_policy) {
        Ok(p) => p,
        Err(error) => return handle_app_error(error),
    };
    let ctx = json!({
        "object_type": tpl.object_type,
        "queryset": payload.items,
        "count": payload.items.len(),
    });
    let output = match render_bounded_template(
        &tpl.template_code,
        &ctx,
        policy,
        &BTreeMap::new(),
        TemplateRenderLimits::default(),
    ) {
        Ok(o) => o,
        Err(error) => return handle_app_error(error),
    };
    let stem = payload
        .filename_stem
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&tpl.name);
    let filename = safe_filename(stem, &tpl.file_extension);
    (
        StatusCode::OK,
        Json(ExportTemplateRenderResponse {
            template_id: tpl.id,
            template_name: tpl.name,
            template_revision: tpl.revision,
            mime_type: tpl.mime_type,
            filename,
            as_attachment: tpl.as_attachment,
            rendered: output.rendered,
            sha256: output.sha256,
            bytes: output.bytes,
        }),
    )
        .into_response()
}
