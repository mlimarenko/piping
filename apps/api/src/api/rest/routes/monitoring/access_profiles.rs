//! Reusable monitoring access profiles (`monitoring_access_profile`) —
//! CRUD, compatibility validation, sample URL preview, and collector
//! `scrape_configs` YAML generation for direct HTTP, mTLS gateway, and static
//! exporter transport modes (`PIP-257`, `PIP-259`).

use std::collections::BTreeMap;

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::Action;
use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};

use super::{ensure_monitoring_config_read, ensure_monitoring_config_write};

pub const ACCESS_PROFILE_MODES: &[&str] = &["direct_http", "mtls_gateway", "static"];

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct AccessProfileEntry {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub description: String,
    pub mode: String,
    pub target_source: String,
    pub scheme: String,
    pub port: Option<i32>,
    pub metrics_path_template: String,
    pub labels: BTreeMap<String, String>,
    pub tls_ca_file: Option<String>,
    pub tls_cert_file: Option<String>,
    pub tls_key_file: Option<String>,
    pub tls_server_name: Option<String>,
    pub tls_insecure_skip_verify: bool,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct AccessProfileListResponse {
    pub items: Vec<AccessProfileEntry>,
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct AccessProfilePayload {
    pub name: String,
    pub slug: String,
    #[serde(default)]
    pub description: Option<String>,
    pub mode: String,
    pub target_source: String,
    pub scheme: String,
    #[serde(default)]
    pub port: Option<i32>,
    pub metrics_path_template: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub tls_ca_file: Option<String>,
    #[serde(default)]
    pub tls_cert_file: Option<String>,
    #[serde(default)]
    pub tls_key_file: Option<String>,
    #[serde(default)]
    pub tls_server_name: Option<String>,
    #[serde(default)]
    pub tls_insecure_skip_verify: Option<bool>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct AccessProfilePreviewRequest {
    pub profile: AccessProfilePayload,
    #[serde(default)]
    pub sample_host: Option<String>,
    #[serde(default)]
    pub sample_ip: Option<String>,
    #[serde(default)]
    pub sample_job: Option<String>,
    #[serde(default)]
    pub sd_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct AccessProfilePreviewResponse {
    pub resolved_target: String,
    pub resolved_path: String,
    pub resolved_url: String,
    pub collector_scrape_config: String,
}

fn reject_inline_secret_material(field: &str, value: Option<&str>) -> Result<Option<String>, AppError> {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if raw.contains('\n')
        || raw.contains('\r')
        || raw.contains("-----BEGIN")
        || raw.to_ascii_uppercase().contains("PRIVATE KEY")
    {
        return Err(AppError::Validation(format!(
            "{field} must be a collector-side file path reference, never inline key or certificate material"
        )));
    }
    if raw.len() > 255 {
        return Err(AppError::Validation(format!(
            "{field} exceeds maximum length of 255 characters"
        )));
    }
    Ok(Some(raw.to_string()))
}

pub struct ValidatedAccessProfile {
    pub name: String,
    pub slug: String,
    pub description: String,
    pub mode: String,
    pub target_source: String,
    pub scheme: String,
    pub port: Option<i32>,
    pub metrics_path_template: String,
    pub labels: BTreeMap<String, String>,
    pub tls_ca_file: Option<String>,
    pub tls_cert_file: Option<String>,
    pub tls_key_file: Option<String>,
    pub tls_server_name: Option<String>,
    pub tls_insecure_skip_verify: bool,
    pub enabled: bool,
}

pub fn validate_access_profile_payload(
    payload: &AccessProfilePayload,
) -> Result<ValidatedAccessProfile, AppError> {
    let name = payload.name.trim();
    if name.is_empty() || name.len() > 128 {
        return Err(AppError::Validation(
            "name must be between 1 and 128 characters".to_string(),
        ));
    }
    let slug = payload.slug.trim().to_ascii_lowercase();
    if slug.is_empty()
        || slug.len() > 128
        || !slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err(AppError::Validation(
            "slug must contain lowercase ASCII letters, digits, '-' or '_' (max 128)".to_string(),
        ));
    }
    let mode = payload.mode.trim().to_ascii_lowercase();
    if !ACCESS_PROFILE_MODES.contains(&mode.as_str()) {
        return Err(AppError::Validation(format!(
            "unsupported access profile mode `{mode}`; expected direct_http, mtls_gateway, or static"
        )));
    }
    let target_source = payload.target_source.trim().to_ascii_lowercase();
    let scheme = payload.scheme.trim().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(AppError::Validation(
            "scheme must be `http` or `https`".to_string(),
        ));
    }
    if let Some(port) = payload.port {
        if !(1..=65535).contains(&port) {
            return Err(AppError::Validation(
                "port must be in the range 1..=65535".to_string(),
            ));
        }
    }
    let metrics_path_template = payload.metrics_path_template.trim().to_string();
    if !metrics_path_template.starts_with('/') || metrics_path_template.len() > 255 {
        return Err(AppError::Validation(
            "metrics_path_template must start with '/' (max 255 characters)".to_string(),
        ));
    }

    match mode.as_str() {
        "mtls_gateway" => {
            if target_source != "host_name" && target_source != "fqdn" {
                return Err(AppError::Validation(
                    "mtls_gateway mode requires target_source `host_name` or `fqdn`".to_string(),
                ));
            }
            if scheme != "https" {
                return Err(AppError::Validation(
                    "mtls_gateway mode requires scheme `https`".to_string(),
                ));
            }
        }
        "static" => {
            if target_source != "explicit" && target_source != "static" {
                return Err(AppError::Validation(
                    "static mode does not accept inventory scope target_source; use `explicit` or `static`".to_string(),
                ));
            }
        }
        _ => {
            if !matches!(
                target_source.as_str(),
                "primary_ip" | "host_name" | "fqdn" | "explicit"
            ) {
                return Err(AppError::Validation(format!(
                    "unsupported target_source `{target_source}` for direct_http"
                )));
            }
        }
    }

    let tls_ca_file = reject_inline_secret_material("tls_ca_file", payload.tls_ca_file.as_deref())?;
    let tls_cert_file =
        reject_inline_secret_material("tls_cert_file", payload.tls_cert_file.as_deref())?;
    let tls_key_file =
        reject_inline_secret_material("tls_key_file", payload.tls_key_file.as_deref())?;
    let tls_server_name =
        reject_inline_secret_material("tls_server_name", payload.tls_server_name.as_deref())?;

    Ok(ValidatedAccessProfile {
        name: name.to_string(),
        slug,
        description: payload.description.clone().unwrap_or_default(),
        mode,
        target_source,
        scheme,
        port: payload.port,
        metrics_path_template,
        labels: payload.labels.clone(),
        tls_ca_file,
        tls_cert_file,
        tls_key_file,
        tls_server_name,
        tls_insecure_skip_verify: payload.tls_insecure_skip_verify.unwrap_or(false),
        enabled: payload.enabled.unwrap_or(true),
    })
}

/// Expand an access profile against a sample host + job into its resolved target,
/// metrics path, and full scrape URL.
pub fn render_access_profile_url(
    profile: &ValidatedAccessProfile,
    sample_host: &str,
    sample_ip: &str,
    sample_job: &str,
) -> (String, String, String) {
    let host_part = match profile.target_source.as_str() {
        "host_name" | "fqdn" => sample_host,
        "explicit" | "static" => sample_host,
        _ => sample_ip,
    };
    let port = profile.port.unwrap_or(if profile.mode == "mtls_gateway" {
        9440
    } else if profile.scheme == "https" {
        443
    } else {
        9100
    });
    let resolved_target = if host_part.contains(':') && !host_part.starts_with('[') {
        format!("[{host_part}]:{port}")
    } else {
        format!("{host_part}:{port}")
    };
    let resolved_path = profile
        .metrics_path_template
        .replace("{job}", sample_job)
        .replace("<job>", sample_job)
        .replace("{exporter}", sample_job)
        .replace("{host}", sample_host);
    let resolved_url = format!("{}://{resolved_target}{resolved_path}", profile.scheme);
    (resolved_target, resolved_path, resolved_url)
}

/// Generate a Prometheus / vmagent `scrape_configs` YAML snippet for this access
/// profile. Uses external file path references for TLS material only and never
/// emits inline secret values (`PIP-259`).
pub fn generate_collector_scrape_config(
    profile: &ValidatedAccessProfile,
    sd_url: &str,
) -> String {
    let job_name = format!("piping-{}", profile.slug);
    let mut lines = vec![
        "scrape_configs:".to_string(),
        format!("  - job_name: {job_name}"),
        format!("    scheme: {}", profile.scheme),
        "    http_sd_configs:".to_string(),
        format!("      - url: {sd_url}"),
        "        refresh_interval: 60s".to_string(),
    ];

    if profile.scheme == "https" {
        lines.push("    tls_config:".to_string());
        if let Some(ca) = &profile.tls_ca_file {
            lines.push(format!("      ca_file: {ca}"));
        } else {
            lines.push("      ca_file: /etc/prometheus/tls/ca.crt".to_string());
        }
        if profile.mode == "mtls_gateway" || profile.tls_cert_file.is_some() {
            let cert = profile
                .tls_cert_file
                .as_deref()
                .unwrap_or("/etc/prometheus/tls/client.crt");
            let key = profile
                .tls_key_file
                .as_deref()
                .unwrap_or("/etc/prometheus/tls/client.key");
            lines.push(format!("      cert_file: {cert}"));
            lines.push(format!("      key_file: {key}"));
        }
        if let Some(sn) = &profile.tls_server_name {
            lines.push(format!("      server_name: {sn}"));
        }
        if profile.tls_insecure_skip_verify {
            lines.push("      insecure_skip_verify: true".to_string());
        }
    }

    lines.push("    relabel_configs:".to_string());
    lines.push("      - source_labels: [piping_job]".to_string());
    lines.push("        regex: (.+)".to_string());
    lines.push("        target_label: job".to_string());

    if profile.mode == "mtls_gateway" {
        lines.push("      - source_labels: [piping_job]".to_string());
        lines.push("        regex: (.+)".to_string());
        lines.push("        target_label: __metrics_path__".to_string());
        lines.push(format!(
            "        replacement: {}",
            profile
                .metrics_path_template
                .replace("{job}", "$1")
                .replace("<job>", "$1")
                .replace("{exporter}", "$1")
        ));
    } else {
        lines.push("      - source_labels: [piping_metrics_path]".to_string());
        lines.push("        regex: (.+)".to_string());
        lines.push("        target_label: __metrics_path__".to_string());
    }

    lines.push("      - source_labels: [piping_scheme]".to_string());
    lines.push("        regex: (https?)".to_string());
    lines.push("        target_label: __scheme__".to_string());

    if profile.slug.contains("blackbox") {
        lines.push("      - source_labels: [__address__]".to_string());
        lines.push("        target_label: __param_target".to_string());
        lines.push("      - source_labels: [piping_blackbox_module]".to_string());
        lines.push("        regex: (.+)".to_string());
        lines.push("        target_label: __param_module".to_string());
    }

    lines.join("\n")
}

fn map_access_profile_row(row: &sqlx::postgres::PgRow) -> Result<AccessProfileEntry, AppError> {
    let labels_val: serde_json::Value = row
        .try_get("labels")
        .unwrap_or_else(|_| serde_json::json!({}));
    let labels: BTreeMap<String, String> = serde_json::from_value(labels_val).unwrap_or_default();
    let created_at: DateTime<Utc> = row
        .try_get("created_at")
        .map_err(classify_sqlx_error_owned)?;
    let updated_at: DateTime<Utc> = row
        .try_get("updated_at")
        .map_err(classify_sqlx_error_owned)?;
    Ok(AccessProfileEntry {
        id: row.try_get("id").map_err(classify_sqlx_error_owned)?,
        name: row.try_get("name").map_err(classify_sqlx_error_owned)?,
        slug: row.try_get("slug").map_err(classify_sqlx_error_owned)?,
        description: row
            .try_get("description")
            .map_err(classify_sqlx_error_owned)?,
        mode: row.try_get("mode").map_err(classify_sqlx_error_owned)?,
        target_source: row
            .try_get("target_source")
            .map_err(classify_sqlx_error_owned)?,
        scheme: row.try_get("scheme").map_err(classify_sqlx_error_owned)?,
        port: row.try_get("port").ok(),
        metrics_path_template: row
            .try_get("metrics_path_template")
            .map_err(classify_sqlx_error_owned)?,
        labels,
        tls_ca_file: row.try_get("tls_ca_file").ok(),
        tls_cert_file: row.try_get("tls_cert_file").ok(),
        tls_key_file: row.try_get("tls_key_file").ok(),
        tls_server_name: row.try_get("tls_server_name").ok(),
        tls_insecure_skip_verify: row
            .try_get("tls_insecure_skip_verify")
            .unwrap_or(false),
        enabled: row.try_get("enabled").unwrap_or(true),
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

const ACCESS_PROFILE_SELECT: &str = r#"
    SELECT id, name, slug, description, mode, target_source, scheme, port,
           metrics_path_template, labels, tls_ca_file, tls_cert_file, tls_key_file,
           tls_server_name, tls_insecure_skip_verify, enabled, created_at, updated_at
    FROM monitoring_access_profile
"#;

/// List monitoring access profiles.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/access-profiles",
    operation_id = "list_monitoring_access_profiles",
    tag = "monitoring",
    responses(
        (status = 200, description = "Monitoring access profiles", body = AccessProfileListResponse),
        (status = "4XX", description = "Rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn list_access_profiles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
) -> Response {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    let rows = match sqlx::query(sqlx::AssertSqlSafe(format!(
        "{ACCESS_PROFILE_SELECT} ORDER BY name ASC, id ASC"
    )))
    .fetch_all(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(rows) => rows,
        Err(error) => return handle_app_error(error),
    };
    let items = match rows
        .iter()
        .map(map_access_profile_row)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };
    let total = items.len() as i64;
    Json(AccessProfileListResponse { items, total }).into_response()
}

/// Get one monitoring access profile.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/access-profiles/{id}",
    operation_id = "get_monitoring_access_profile",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Access profile ID")),
    responses(
        (status = 200, description = "Monitoring access profile", body = AccessProfileEntry),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn get_access_profile(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Response {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    let row = match sqlx::query(sqlx::AssertSqlSafe(format!(
        "{ACCESS_PROFILE_SELECT} WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(Some(row)) => row,
        Ok(None) => return handle_app_error(AppError::NotFound("Access profile not found".into())),
        Err(error) => return handle_app_error(error),
    };
    match map_access_profile_row(&row) {
        Ok(entry) => Json(entry).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Create a monitoring access profile.
#[utoipa::path(
    post,
    path = "/api/v1/monitoring/access-profiles",
    operation_id = "create_monitoring_access_profile",
    tag = "monitoring",
    request_body = AccessProfilePayload,
    responses(
        (status = 201, description = "Monitoring access profile created", body = AccessProfileEntry),
        (status = "4XX", description = "Rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn create_access_profile(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<AccessProfilePayload>,
) -> Response {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Create).await
    {
        return handle_app_error(error);
    }
    let validated = match validate_access_profile_payload(&payload) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let labels_json = serde_json::to_value(&validated.labels).unwrap_or_else(|_| serde_json::json!({}));
    let row = match sqlx::query(
        r#"
        INSERT INTO monitoring_access_profile (
            name, slug, description, mode, target_source, scheme, port,
            metrics_path_template, labels, tls_ca_file, tls_cert_file, tls_key_file,
            tls_server_name, tls_insecure_skip_verify, enabled
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
        RETURNING id, name, slug, description, mode, target_source, scheme, port,
                  metrics_path_template, labels, tls_ca_file, tls_cert_file, tls_key_file,
                  tls_server_name, tls_insecure_skip_verify, enabled, created_at, updated_at
        "#,
    )
    .bind(&validated.name)
    .bind(&validated.slug)
    .bind(&validated.description)
    .bind(&validated.mode)
    .bind(&validated.target_source)
    .bind(&validated.scheme)
    .bind(validated.port)
    .bind(&validated.metrics_path_template)
    .bind(labels_json)
    .bind(validated.tls_ca_file.as_deref())
    .bind(validated.tls_cert_file.as_deref())
    .bind(validated.tls_key_file.as_deref())
    .bind(validated.tls_server_name.as_deref())
    .bind(validated.tls_insecure_skip_verify)
    .bind(validated.enabled)
    .fetch_one(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(row) => row,
        Err(error) => return handle_app_error(error),
    };
    match map_access_profile_row(&row) {
        Ok(entry) => (StatusCode::CREATED, Json(entry)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a monitoring access profile.
#[utoipa::path(
    put,
    path = "/api/v1/monitoring/access-profiles/{id}",
    operation_id = "update_monitoring_access_profile",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Access profile ID")),
    request_body = AccessProfilePayload,
    responses(
        (status = 200, description = "Monitoring access profile updated", body = AccessProfileEntry),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn update_access_profile(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<AccessProfilePayload>,
) -> Response {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Update).await
    {
        return handle_app_error(error);
    }
    let validated = match validate_access_profile_payload(&payload) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let labels_json = serde_json::to_value(&validated.labels).unwrap_or_else(|_| serde_json::json!({}));
    let row = match sqlx::query(
        r#"
        UPDATE monitoring_access_profile
        SET name = $2, slug = $3, description = $4, mode = $5, target_source = $6,
            scheme = $7, port = $8, metrics_path_template = $9, labels = $10,
            tls_ca_file = $11, tls_cert_file = $12, tls_key_file = $13,
            tls_server_name = $14, tls_insecure_skip_verify = $15, enabled = $16,
            updated_at = now()
        WHERE id = $1
        RETURNING id, name, slug, description, mode, target_source, scheme, port,
                  metrics_path_template, labels, tls_ca_file, tls_cert_file, tls_key_file,
                  tls_server_name, tls_insecure_skip_verify, enabled, created_at, updated_at
        "#,
    )
    .bind(id)
    .bind(&validated.name)
    .bind(&validated.slug)
    .bind(&validated.description)
    .bind(&validated.mode)
    .bind(&validated.target_source)
    .bind(&validated.scheme)
    .bind(validated.port)
    .bind(&validated.metrics_path_template)
    .bind(labels_json)
    .bind(validated.tls_ca_file.as_deref())
    .bind(validated.tls_cert_file.as_deref())
    .bind(validated.tls_key_file.as_deref())
    .bind(validated.tls_server_name.as_deref())
    .bind(validated.tls_insecure_skip_verify)
    .bind(validated.enabled)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(Some(row)) => row,
        Ok(None) => return handle_app_error(AppError::NotFound("Access profile not found".into())),
        Err(error) => return handle_app_error(error),
    };
    match map_access_profile_row(&row) {
        Ok(entry) => Json(entry).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a monitoring access profile.
#[utoipa::path(
    delete,
    path = "/api/v1/monitoring/access-profiles/{id}",
    operation_id = "delete_monitoring_access_profile",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Access profile ID")),
    responses(
        (status = 204, description = "Monitoring access profile deleted"),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn delete_access_profile(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Response {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Delete).await
    {
        return handle_app_error(error);
    }
    let result = match sqlx::query("DELETE FROM monitoring_access_profile WHERE id = $1")
        .bind(id)
        .execute(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(res) => res,
        Err(error) => return handle_app_error(error),
    };
    if result.rows_affected() == 0 {
        return handle_app_error(AppError::NotFound("Access profile not found".into()));
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Preview the resolved scrape URL and collector scrape_configs YAML for a draft access profile.
#[utoipa::path(
    post,
    path = "/api/v1/monitoring/access-profiles/preview",
    operation_id = "preview_monitoring_access_profile",
    tag = "monitoring",
    request_body = AccessProfilePreviewRequest,
    responses(
        (status = 200, description = "Resolved URL and collector config preview", body = AccessProfilePreviewResponse),
        (status = "4XX", description = "Validation error", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn preview_access_profile(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<AccessProfilePreviewRequest>,
) -> Response {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    let validated = match validate_access_profile_payload(&payload.profile) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let sample_host = payload
        .sample_host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("app-01.example.internal");
    let sample_ip = payload
        .sample_ip
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("192.0.2.10");
    let sample_job = payload
        .sample_job
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("node");
    let sd_url = payload
        .sd_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("https://piping.example/api/v1/monitoring/sd");

    let (resolved_target, resolved_path, resolved_url) =
        render_access_profile_url(&validated, sample_host, sample_ip, sample_job);
    let collector_scrape_config = generate_collector_scrape_config(&validated, sd_url);

    Json(AccessProfilePreviewResponse {
        resolved_target,
        resolved_path,
        resolved_url,
        collector_scrape_config,
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gateway_payload() -> AccessProfilePayload {
        AccessProfilePayload {
            name: "mTLS Exporter Gateway".into(),
            slug: "mtls-gateway".into(),
            description: Some("Shared mTLS exporter gateway".into()),
            mode: "mtls_gateway".into(),
            target_source: "host_name".into(),
            scheme: "https".into(),
            port: Some(9440),
            metrics_path_template: "/{job}/metrics".into(),
            labels: BTreeMap::new(),
            tls_ca_file: Some("/etc/vmagent/tls/ca.crt".into()),
            tls_cert_file: Some("/etc/vmagent/tls/client.crt".into()),
            tls_key_file: Some("/etc/vmagent/tls/client.key".into()),
            tls_server_name: None,
            tls_insecure_skip_verify: Some(false),
            enabled: Some(true),
        }
    }

    #[test]
    fn validates_gateway_direct_static_rules_and_rejects_inline_secrets() {
        let valid = validate_access_profile_payload(&gateway_payload()).expect("valid gateway");
        let (target, path, url) =
            render_access_profile_url(&valid, "web-01.nodes.piping.space", "192.0.2.5", "node");
        assert_eq!(target, "web-01.nodes.piping.space:9440");
        assert_eq!(path, "/node/metrics");
        assert_eq!(url, "https://web-01.nodes.piping.space:9440/node/metrics");

        // Gateway with primary_ip is rejected.
        let mut bad_gw = gateway_payload();
        bad_gw.target_source = "primary_ip".into();
        assert!(validate_access_profile_payload(&bad_gw).is_err());

        // Static with inventory scope target_source is rejected.
        let mut bad_static = gateway_payload();
        bad_static.mode = "static".into();
        bad_static.target_source = "primary_ip".into();
        assert!(validate_access_profile_payload(&bad_static).is_err());

        // Inline PEM key material is rejected.
        let mut bad_tls = gateway_payload();
        bad_tls.tls_key_file = Some("-----BEGIN PRIVATE KEY-----\nSECRET".into());
        assert!(validate_access_profile_payload(&bad_tls).is_err());
    }

    #[test]
    fn generates_collector_scrape_config_without_secret_values() {
        let valid = validate_access_profile_payload(&gateway_payload()).expect("valid gateway");
        let yaml = generate_collector_scrape_config(
            &valid,
            "https://piping.space/api/v1/monitoring/sd",
        );
        assert!(yaml.contains("scrape_configs:"));
        assert!(yaml.contains("scheme: https"));
        assert!(yaml.contains("ca_file: /etc/vmagent/tls/ca.crt"));
        assert!(yaml.contains("cert_file: /etc/vmagent/tls/client.crt"));
        assert!(yaml.contains("key_file: /etc/vmagent/tls/client.key"));
        assert!(yaml.contains("target_label: __metrics_path__"));
        assert!(yaml.contains("replacement: /$1/metrics"));
        assert!(!yaml.contains("BEGIN PRIVATE KEY"));
    }
}
