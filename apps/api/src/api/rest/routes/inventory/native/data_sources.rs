//! Cohesive inventory remote data-source owner (`inventory_data_source`,
//! `inventory_data_source_revision`, `inventory_data_file`) supporting HTTPS
//! and Git HTTPS immutable snapshots with shared SSRF/credential guards,
//! path traversal guards, pre-promotion JSON/template validation, atomic
//! promotion, and cancellation lifecycle (`PIP-378`, `PIP-377`, `PIP-379`).

use std::collections::BTreeSet;
use std::net::IpAddr;

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::Row;
use url::Url;
use uuid::Uuid;

use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};
use piping_inventory_domain::shared::ssrf::is_private_or_internal_ip;
use piping_inventory_domain::shared::template_renderer::{
    TemplateRenderLimits, validate_template_syntax,
};

use super::super::ensure_access;

pub const DATA_SOURCE_TYPES: &[&str] = &["https", "git_https"];
pub const MAX_SNAPSHOT_FILES: usize = 256;
pub const MAX_FILE_BYTES: usize = 256 * 1024;
pub const MAX_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;

/// Validate a remote data-source URL strictly:
/// - HTTPS only (no http/file/ssh/git/local paths)
/// - No embedded username/password credentials in URL
/// - Rejects literal private/loopback/link-local/metadata IP addresses via shared `ssrf.rs`
pub fn validate_data_source_url(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|_| {
        AppError::Validation("source_url must be a valid HTTPS URL".to_string())
    })?;
    if parsed.scheme() != "https" {
        return Err(AppError::Validation(
            "source_url must use https:// scheme; http, file, ssh, and local paths are forbidden"
                .to_string(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::Validation(
            "source_url must not contain embedded credentials".to_string(),
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err(AppError::Validation(
            "source_url must specify a hostname".to_string(),
        ));
    };
    let lower_host = host.to_ascii_lowercase();
    if lower_host == "localhost"
        || lower_host.ends_with(".localhost")
        || lower_host == "metadata.google.internal"
    {
        return Err(AppError::Validation(format!(
            "source_url host `{host}` is forbidden by SSRF policy"
        )));
    }
    if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>()
        && is_private_or_internal_ip(ip)
    {
        return Err(AppError::Validation(format!(
            "source_url target IP `{ip}` is forbidden by SSRF policy"
        )));
    }
    Ok(trimmed.to_string())
}

/// Validate one immutable snapshot entry path: strictly relative, POSIX-safe,
/// no traversal (`..`), no leading `/`, no backslashes, no `.git` escape.
pub fn validate_snapshot_path(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return Err(AppError::Validation(
            "snapshot file path must be between 1 and 512 characters".to_string(),
        ));
    }
    if trimmed.starts_with('/') || trimmed.contains('\\') || trimmed.contains('\0') {
        return Err(AppError::Validation(format!(
            "invalid snapshot file path `{trimmed}`: absolute paths and backslashes are forbidden"
        )));
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." || segment == ".git" {
            return Err(AppError::Validation(format!(
                "invalid snapshot file path `{trimmed}`: path traversal and .git entries are forbidden"
            )));
        }
    }
    Ok(trimmed.to_string())
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct SnapshotFileInput {
    pub path: String,
    pub content_text: String,
    #[serde(default)]
    pub is_symlink: Option<bool>,
}

pub struct ValidatedSnapshotFile {
    pub path: String,
    pub sha256: String,
    pub size_bytes: usize,
    pub content_text: String,
}

/// Validate an entire immutable file snapshot before promotion:
/// - rejects symlinks, traversal, duplicate paths, size/count overflow
/// - validates `.json` files as JSON and `.j2`/`.jinja` files via shared MiniJinja validator
/// - computes deterministic manifest SHA-256 over sorted `(path, sha256)` entries
pub fn validate_and_hash_snapshot(
    files: &[SnapshotFileInput],
) -> Result<(String, Vec<ValidatedSnapshotFile>), AppError> {
    if files.len() > MAX_SNAPSHOT_FILES {
        return Err(AppError::Validation(format!(
            "snapshot exceeds maximum of {MAX_SNAPSHOT_FILES} files"
        )));
    }
    let mut seen = BTreeSet::new();
    let mut total_bytes = 0usize;
    let mut validated = Vec::with_capacity(files.len());

    for file in files {
        if file.is_symlink.unwrap_or(false) {
            return Err(AppError::Validation(format!(
                "symlink entry `{}` is forbidden in data-source snapshots",
                file.path
            )));
        }
        let path = validate_snapshot_path(&file.path)?;
        if !seen.insert(path.clone()) {
            return Err(AppError::Validation(format!(
                "duplicate file path `{path}` in snapshot"
            )));
        }
        let size_bytes = file.content_text.len();
        if size_bytes > MAX_FILE_BYTES {
            return Err(AppError::Validation(format!(
                "file `{path}` exceeds maximum size of {MAX_FILE_BYTES} bytes"
            )));
        }
        total_bytes = total_bytes.saturating_add(size_bytes);
        if total_bytes > MAX_SNAPSHOT_BYTES {
            return Err(AppError::Validation(format!(
                "snapshot exceeds maximum total size of {MAX_SNAPSHOT_BYTES} bytes"
            )));
        }

        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".json") {
            serde_json::from_str::<serde_json::Value>(&file.content_text).map_err(|err| {
                AppError::Validation(format!("invalid JSON in `{path}`: {err}"))
            })?;
        } else if lower.ends_with(".j2") || lower.ends_with(".jinja") || lower.ends_with(".jinja2")
        {
            validate_template_syntax(&file.content_text, TemplateRenderLimits::default()).map_err(
                |err| {
                    AppError::Validation(format!("template syntax error in `{path}`: {err}"))
                },
            )?;
        }

        let sha256 = hex::encode(Sha256::digest(file.content_text.as_bytes()));
        validated.push(ValidatedSnapshotFile {
            path,
            sha256,
            size_bytes,
            content_text: file.content_text.clone(),
        });
    }

    validated.sort_by(|a, b| a.path.cmp(&b.path));
    let mut manifest_hasher = Sha256::new();
    for entry in &validated {
        manifest_hasher.update(entry.path.as_bytes());
        manifest_hasher.update(b":");
        manifest_hasher.update(entry.sha256.as_bytes());
        manifest_hasher.update(b"\n");
    }
    let manifest_sha256 = hex::encode(manifest_hasher.finalize());
    Ok((manifest_sha256, validated))
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DataSourceEntry {
    pub id: Uuid,
    pub name: String,
    pub source_type: String,
    pub source_url: String,
    pub git_ref: String,
    pub description: String,
    pub enabled: bool,
    pub active_revision_id: Option<Uuid>,
    pub last_attempt_status: String,
    pub last_attempt_error: String,
    pub last_attempt_request_id: Option<String>,
    pub last_attempt_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DataSourceListResponse {
    pub items: Vec<DataSourceEntry>,
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct DataSourcePayload {
    pub name: String,
    pub source_type: String,
    pub source_url: String,
    #[serde(default)]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DataSourceRevisionEntry {
    pub id: Uuid,
    pub data_source_id: Uuid,
    pub commit_sha: String,
    pub manifest_sha256: String,
    pub status: String,
    pub error_message: String,
    pub request_id: Option<String>,
    pub created_at: String,
    pub promoted_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DataSourceRevisionListResponse {
    pub items: Vec<DataSourceRevisionEntry>,
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct SyncDataSourceRequest {
    #[serde(default)]
    pub commit_sha: Option<String>,
    pub files: Vec<SnapshotFileInput>,
}

fn map_source_row(row: &sqlx::postgres::PgRow) -> Result<DataSourceEntry, AppError> {
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
    let last_attempt_at: Option<DateTime<Utc>> = row.try_get("last_attempt_at")?;
    Ok(DataSourceEntry {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        source_type: row.try_get("source_type")?,
        source_url: row.try_get("source_url")?,
        git_ref: row.try_get("git_ref")?,
        description: row.try_get("description")?,
        enabled: row.try_get("enabled")?,
        active_revision_id: row.try_get("active_revision_id")?,
        last_attempt_status: row.try_get("last_attempt_status")?,
        last_attempt_error: row.try_get("last_attempt_error")?,
        last_attempt_request_id: row.try_get("last_attempt_request_id")?,
        last_attempt_at: last_attempt_at.map(|t| t.to_rfc3339()),
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

fn map_revision_row(row: &sqlx::postgres::PgRow) -> Result<DataSourceRevisionEntry, AppError> {
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let promoted_at: Option<DateTime<Utc>> = row.try_get("promoted_at")?;
    Ok(DataSourceRevisionEntry {
        id: row.try_get("id")?,
        data_source_id: row.try_get("data_source_id")?,
        commit_sha: row.try_get("commit_sha")?,
        manifest_sha256: row.try_get("manifest_sha256")?,
        status: row.try_get("status")?,
        error_message: row.try_get("error_message")?,
        request_id: row.try_get("request_id")?,
        created_at: created_at.to_rfc3339(),
        promoted_at: promoted_at.map(|t| t.to_rfc3339()),
    })
}

/// List inventory data sources.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/data-sources",
    tag = "inventory",
    responses((status = 200, description = "Data sources listed", body = DataSourceListResponse)),
)]
pub async fn list_data_sources(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_access(&state, &request_context, Action::Read, ResourceType::Inventory).await
    {
        return handle_app_error(error);
    }
    let rows = match sqlx::query(
        "SELECT id, name, source_type, source_url, git_ref, description, enabled, \
                active_revision_id, last_attempt_status, last_attempt_error, \
                last_attempt_request_id, last_attempt_at, created_at, updated_at \
           FROM inventory_data_source ORDER BY name ASC, id ASC",
    )
    .fetch_all(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        match map_source_row(row) {
            Ok(item) => items.push(item),
            Err(error) => return handle_app_error(error),
        }
    }
    let total = items.len() as i64;
    (StatusCode::OK, Json(DataSourceListResponse { items, total })).into_response()
}

/// Create an inventory data source (HTTPS or Git HTTPS) with SSRF/credential checks.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/data-sources",
    tag = "inventory",
    request_body = DataSourcePayload,
    responses((status = 201, description = "Data source created", body = DataSourceEntry)),
)]
pub async fn create_data_source(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<DataSourcePayload>,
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
    if name.is_empty() || name.len() > 100 {
        return handle_app_error(AppError::Validation(
            "name must be between 1 and 100 characters".to_string(),
        ));
    }
    let source_type = payload.source_type.trim().to_ascii_lowercase();
    if !DATA_SOURCE_TYPES.contains(&source_type.as_str()) {
        return handle_app_error(AppError::Validation(format!(
            "invalid source_type `{source_type}`; expected https or git_https"
        )));
    }
    let source_url = match validate_data_source_url(&payload.source_url) {
        Ok(u) => u,
        Err(error) => return handle_app_error(error),
    };
    let row = match sqlx::query(
        "INSERT INTO inventory_data_source ( \
             id, name, source_type, source_url, git_ref, description, enabled \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7) \
         RETURNING id, name, source_type, source_url, git_ref, description, enabled, \
                   active_revision_id, last_attempt_status, last_attempt_error, \
                   last_attempt_request_id, last_attempt_at, created_at, updated_at",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(source_type)
    .bind(source_url)
    .bind(payload.git_ref.unwrap_or_default().trim().to_string())
    .bind(payload.description.unwrap_or_default().trim().to_string())
    .bind(payload.enabled.unwrap_or(true))
    .fetch_one(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(row) => row,
        Err(error) => return handle_app_error(error),
    };
    match map_source_row(&row) {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete an inventory data source.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/data-sources/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Data source id")),
    responses((status = 204, description = "Data source deleted")),
)]
pub async fn delete_data_source(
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
    let res = match sqlx::query("DELETE FROM inventory_data_source WHERE id = $1")
        .bind(id)
        .execute(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    if res.rows_affected() == 0 {
        return handle_app_error(AppError::NotFound("Data source not found".to_string()));
    }
    StatusCode::NO_CONTENT.into_response()
}

/// List immutable revisions for one data source.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/data-sources/{id}/revisions",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Data source id")),
    responses((status = 200, description = "Revisions listed", body = DataSourceRevisionListResponse)),
)]
pub async fn list_data_source_revisions(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_access(&state, &request_context, Action::Read, ResourceType::Inventory).await
    {
        return handle_app_error(error);
    }
    let rows = match sqlx::query(
        "SELECT id, data_source_id, commit_sha, manifest_sha256, status, error_message, \
                request_id, created_at, promoted_at \
           FROM inventory_data_source_revision \
          WHERE data_source_id = $1 \
          ORDER BY created_at DESC, id DESC \
          LIMIT 50",
    )
    .bind(id)
    .fetch_all(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        match map_revision_row(row) {
            Ok(item) => items.push(item),
            Err(error) => return handle_app_error(error),
        }
    }
    let total = items.len() as i64;
    (
        StatusCode::OK,
        Json(DataSourceRevisionListResponse { items, total }),
    )
        .into_response()
}

/// Validate and atomically promote an immutable file snapshot for a data source.
/// Failed validation records the failed attempt WITHOUT altering `active_revision_id`.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/data-sources/{id}/sync",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Data source id")),
    request_body = SyncDataSourceRequest,
    responses((status = 201, description = "Snapshot revision promoted", body = DataSourceRevisionEntry)),
)]
pub async fn sync_data_source(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<SyncDataSourceRequest>,
) -> impl IntoResponse {
    let req_id_str = request_id.0.clone();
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

    let (manifest_sha256, validated_files) = match validate_and_hash_snapshot(&payload.files) {
        Ok(v) => v,
        Err(error) => {
            // Record failed attempt without touching active_revision_id!
            let _ = sqlx::query(
                "UPDATE inventory_data_source \
                    SET last_attempt_status = 'failed', \
                        last_attempt_error = $2, \
                        last_attempt_request_id = $3, \
                        last_attempt_at = now(), \
                        updated_at = now() \
                  WHERE id = $1",
            )
            .bind(id)
            .bind(error.to_string())
            .bind(&req_id_str)
            .execute(&state.db_pool)
            .await;
            return handle_app_error(error);
        }
    };

    let mut tx = match state.db_pool.begin().await.map_err(classify_sqlx_error_owned) {
        Ok(tx) => tx,
        Err(error) => return handle_app_error(error),
    };
    let exists: Option<Uuid> = match sqlx::query_scalar(
        "SELECT id FROM inventory_data_source WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    if exists.is_none() {
        return handle_app_error(AppError::NotFound("Data source not found".to_string()));
    }

    let rev_id = Uuid::now_v7();
    let commit_sha = payload.commit_sha.unwrap_or_default().trim().to_string();
    let rev_row = match sqlx::query(
        "INSERT INTO inventory_data_source_revision ( \
             id, data_source_id, commit_sha, manifest_sha256, status, request_id, promoted_at \
         ) VALUES ($1, $2, $3, $4, 'accepted', $5, now()) \
         RETURNING id, data_source_id, commit_sha, manifest_sha256, status, error_message, \
                   request_id, created_at, promoted_at",
    )
    .bind(rev_id)
    .bind(id)
    .bind(&commit_sha)
    .bind(&manifest_sha256)
    .bind(&req_id_str)
    .fetch_one(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };

    for file in &validated_files {
        if let Err(error) = sqlx::query(
            "INSERT INTO inventory_data_file (id, revision_id, path, sha256, size_bytes, content_text) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(Uuid::now_v7())
        .bind(rev_id)
        .bind(&file.path)
        .bind(&file.sha256)
        .bind(file.size_bytes as i32)
        .bind(&file.content_text)
        .execute(&mut *tx)
        .await
        .map_err(classify_sqlx_error_owned)
        {
            return handle_app_error(error);
        }
    }

    if let Err(error) = sqlx::query(
        "UPDATE inventory_data_source \
            SET active_revision_id = $2, \
                last_attempt_status = 'succeeded', \
                last_attempt_error = '', \
                last_attempt_request_id = $3, \
                last_attempt_at = now(), \
                updated_at = now() \
          WHERE id = $1",
    )
    .bind(id)
    .bind(rev_id)
    .bind(&req_id_str)
    .execute(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        return handle_app_error(error);
    }

    if let Err(error) = tx.commit().await.map_err(classify_sqlx_error_owned) {
        return handle_app_error(error);
    }

    match map_revision_row(&rev_row) {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Cancel a staged revision; returns 409 Conflict if already promoted (`PIP-379`).
#[utoipa::path(
    post,
    path = "/api/v1/inventory/data-sources/{id}/revisions/{rev_id}/cancel",
    tag = "inventory",
    params(
        ("id" = Uuid, Path, description = "Data source id"),
        ("rev_id" = Uuid, Path, description = "Revision id"),
    ),
    responses((status = 200, description = "Revision canceled", body = DataSourceRevisionEntry)),
)]
pub async fn cancel_data_source_revision(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path((id, rev_id)): Path<(Uuid, Uuid)>,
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

    let mut tx = match state.db_pool.begin().await.map_err(classify_sqlx_error_owned) {
        Ok(tx) => tx,
        Err(error) => return handle_app_error(error),
    };
    let status: Option<String> = match sqlx::query_scalar(
        "SELECT status FROM inventory_data_source_revision \
          WHERE id = $1 AND data_source_id = $2 FOR UPDATE",
    )
    .bind(rev_id)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let Some(status) = status else {
        return handle_app_error(AppError::NotFound("Revision not found".to_string()));
    };
    if status == "accepted" {
        return handle_app_error(AppError::Conflict(
            "revision was already promoted and applied; cannot cancel post-commit".to_string(),
        ));
    }

    let row = match sqlx::query(
        "UPDATE inventory_data_source_revision \
            SET status = 'canceled' \
          WHERE id = $1 \
      RETURNING id, data_source_id, commit_sha, manifest_sha256, status, error_message, \
                request_id, created_at, promoted_at",
    )
    .bind(rev_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    let _ = sqlx::query(
        "UPDATE inventory_data_source \
            SET last_attempt_status = 'canceled', last_attempt_at = now(), updated_at = now() \
          WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await;
    if let Err(error) = tx.commit().await.map_err(classify_sqlx_error_owned) {
        return handle_app_error(error);
    }
    match map_revision_row(&row) {
        Ok(item) => (StatusCode::OK, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_https_no_credentials_and_ssrf_policy() {
        assert!(validate_data_source_url("https://configs.example.com/repo.git").is_ok());
        assert!(validate_data_source_url("http://configs.example.com/repo.git").is_err());
        assert!(validate_data_source_url("file:///etc/passwd").is_err());
        assert!(validate_data_source_url("https://user:pass@configs.example.com/repo.git").is_err());
        assert!(validate_data_source_url("https://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_data_source_url("https://127.0.0.1/internal").is_err());
        assert!(validate_data_source_url("https://localhost/internal").is_err());
    }

    #[test]
    fn rejects_traversal_symlinks_dotgit_and_invalid_templates_before_promotion() {
        assert!(validate_snapshot_path("templates/edge.j2").is_ok());
        assert!(validate_snapshot_path("../secret.txt").is_err());
        assert!(validate_snapshot_path("/etc/hosts").is_err());
        assert!(validate_snapshot_path(".git/config").is_err());

        let symlink_err = validate_and_hash_snapshot(&[SnapshotFileInput {
            path: "link.j2".to_string(),
            content_text: "ok".to_string(),
            is_symlink: Some(true),
        }]);
        assert!(symlink_err.is_err());

        let bad_json = validate_and_hash_snapshot(&[SnapshotFileInput {
            path: "contexts/site.json".to_string(),
            content_text: "{not-json".to_string(),
            is_symlink: None,
        }]);
        assert!(bad_json.is_err());

        let bad_tpl = validate_and_hash_snapshot(&[SnapshotFileInput {
            path: "templates/base.j2".to_string(),
            content_text: "{% if x %}unclosed".to_string(),
            is_symlink: None,
        }]);
        assert!(bad_tpl.is_err());

        let (h1, files) = validate_and_hash_snapshot(&[
            SnapshotFileInput {
                path: "templates/base.j2".to_string(),
                content_text: "hostname {{ name }}".to_string(),
                is_symlink: None,
            },
            SnapshotFileInput {
                path: "contexts/site.json".to_string(),
                content_text: r#"{"ntp":"10.0.0.1"}"#.to_string(),
                is_symlink: None,
            },
        ])
        .expect("valid snapshot");
        assert_eq!(files.len(), 2);
        assert_eq!(h1.len(), 64);
    }
}
