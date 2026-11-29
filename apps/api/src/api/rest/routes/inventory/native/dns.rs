//! Cohesive DNS inventory owner (`inventory_dns_view`, `inventory_dns_zone`,
//! `inventory_dns_record`) with canonical DNS name normalization, RR-type
//! validation (A/AAAA/CNAME/PTR), CNAME exclusivity, and nonempty zone delete
//! protection (`PIP-438`, `PIP-437`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, QueryBuilder, Row};
use uuid::Uuid;

use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};

use super::super::ensure_access;

pub const DNS_ZONE_STATUSES: &[&str] = &["active", "disabled", "reserved"];
pub const DNS_RECORD_TYPES: &[&str] = &["A", "AAAA", "CNAME", "PTR"];
pub const DNS_RECORD_STATUSES: &[&str] = &["active", "disabled", "draft"];

/// Canonical DNS name normalizer: strips a single trailing dot, lowercases
/// ASCII labels, and enforces RFC 1035 label (1..=63) and total (<=253) bounds.
pub fn normalize_dns_name(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    let without_dot = trimmed.strip_suffix('.').unwrap_or(trimmed);
    if without_dot.is_empty() || without_dot.len() > 253 {
        return Err(AppError::Validation(format!(
            "DNS name `{raw}` must be between 1 and 253 characters"
        )));
    }
    let lower = without_dot.to_ascii_lowercase();
    for label in lower.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(AppError::Validation(format!(
                "DNS name `{raw}` contains an invalid label length"
            )));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(AppError::Validation(format!(
                "DNS label `{label}` cannot start or end with `-`"
            )));
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return Err(AppError::Validation(format!(
                "DNS label `{label}` contains invalid characters"
            )));
        }
    }
    Ok(lower)
}

/// Resolve a relative owner name (`@`, `www`) or FQDN (`www.example.com.`)
/// against `zone_fqdn`, rejecting names that fall outside the zone.
pub fn resolve_record_fqdn(raw_name: &str, zone_fqdn: &str) -> Result<String, AppError> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() || trimmed == "@" {
        return Ok(zone_fqdn.to_string());
    }
    if trimmed.ends_with('.') {
        let fqdn = normalize_dns_name(trimmed)?;
        if fqdn == zone_fqdn || fqdn.ends_with(&format!(".{zone_fqdn}")) {
            return Ok(fqdn);
        }
        return Err(AppError::Validation(format!(
            "record FQDN `{fqdn}` is outside zone `{zone_fqdn}`"
        )));
    }
    let rel = normalize_dns_name(trimmed)?;
    if rel == zone_fqdn || rel.ends_with(&format!(".{zone_fqdn}")) {
        return Ok(rel);
    }
    let combined = format!("{rel}.{zone_fqdn}");
    normalize_dns_name(&combined)
}

/// Validate RR-type value and return canonical normalized representation for
/// duplicate detection without distorting the user-supplied value.
pub fn normalize_dns_record_value(record_type: &str, raw_value: &str) -> Result<String, AppError> {
    let trimmed = raw_value.trim();
    match record_type {
        "A" => {
            let ip: Ipv4Addr = trimmed.parse().map_err(|_| {
                AppError::Validation(format!(
                    "A record value `{trimmed}` must be a valid IPv4 address"
                ))
            })?;
            Ok(ip.to_string())
        }
        "AAAA" => {
            let ip: Ipv6Addr = trimmed.parse().map_err(|_| {
                AppError::Validation(format!(
                    "AAAA record value `{trimmed}` must be a valid IPv6 address"
                ))
            })?;
            Ok(ip.to_string())
        }
        "CNAME" | "PTR" => normalize_dns_name(trimmed),
        other => Err(AppError::Validation(format!(
            "unsupported DNS record_type `{other}`; expected A, AAAA, CNAME, or PTR"
        ))),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DnsViewEntry {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub is_default: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DnsViewListResponse {
    pub items: Vec<DnsViewEntry>,
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct DnsViewPayload {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub is_default: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DnsZoneEntry {
    pub id: Uuid,
    pub view_id: Uuid,
    pub name: String,
    pub normalized_name: String,
    pub status: String,
    pub default_ttl: i32,
    pub description: String,
    pub comments: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DnsZoneListResponse {
    pub items: Vec<DnsZoneEntry>,
    pub total: i64,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DnsZoneListQuery {
    pub view_id: Option<Uuid>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct DnsZonePayload {
    pub view_id: Uuid,
    pub name: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub default_ttl: Option<i32>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub comments: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DnsRecordEntry {
    pub id: Uuid,
    pub zone_id: Uuid,
    pub name: String,
    pub fqdn: String,
    pub record_type: String,
    pub value: String,
    pub normalized_value: String,
    pub ip_address_id: Option<Uuid>,
    pub ttl: Option<i32>,
    pub status: String,
    pub description: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DnsRecordListResponse {
    pub items: Vec<DnsRecordEntry>,
    pub total: i64,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DnsRecordListQuery {
    pub zone_id: Option<Uuid>,
    pub record_type: Option<String>,
    pub ip_address_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct DnsRecordPayload {
    pub zone_id: Uuid,
    pub name: String,
    pub record_type: String,
    pub value: String,
    #[serde(default)]
    pub ip_address_id: Option<Uuid>,
    #[serde(default)]
    pub ttl: Option<i32>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

fn map_view_row(row: &sqlx::postgres::PgRow) -> Result<DnsViewEntry, AppError> {
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
    Ok(DnsViewEntry {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        is_default: row.try_get("is_default")?,
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

fn map_zone_row(row: &sqlx::postgres::PgRow) -> Result<DnsZoneEntry, AppError> {
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
    Ok(DnsZoneEntry {
        id: row.try_get("id")?,
        view_id: row.try_get("view_id")?,
        name: row.try_get("name")?,
        normalized_name: row.try_get("normalized_name")?,
        status: row.try_get("status")?,
        default_ttl: row.try_get("default_ttl")?,
        description: row.try_get("description")?,
        comments: row.try_get("comments")?,
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

fn map_record_row(row: &sqlx::postgres::PgRow) -> Result<DnsRecordEntry, AppError> {
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
    Ok(DnsRecordEntry {
        id: row.try_get("id")?,
        zone_id: row.try_get("zone_id")?,
        name: row.try_get("name")?,
        fqdn: row.try_get("fqdn")?,
        record_type: row.try_get("record_type")?,
        value: row.try_get("value")?,
        normalized_value: row.try_get("normalized_value")?,
        ip_address_id: row.try_get("ip_address_id")?,
        ttl: row.try_get("ttl")?,
        status: row.try_get("status")?,
        description: row.try_get("description")?,
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

/// List DNS views.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/dns/views",
    tag = "inventory",
    responses((status = 200, description = "DNS views listed", body = DnsViewListResponse)),
)]
pub async fn list_dns_views(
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
        "SELECT id, name, description, is_default, created_at, updated_at \
           FROM inventory_dns_view ORDER BY name ASC, id ASC",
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
        match map_view_row(row) {
            Ok(item) => items.push(item),
            Err(error) => return handle_app_error(error),
        }
    }
    let total = items.len() as i64;
    (StatusCode::OK, Json(DnsViewListResponse { items, total })).into_response()
}

/// Create a DNS view.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/dns/views",
    tag = "inventory",
    request_body = DnsViewPayload,
    responses((status = 201, description = "DNS view created", body = DnsViewEntry)),
)]
pub async fn create_dns_view(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<DnsViewPayload>,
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
            "view name must be between 1 and 100 characters".to_string(),
        ));
    }
    let row = match sqlx::query(
        "INSERT INTO inventory_dns_view (id, name, description, is_default) \
         VALUES ($1, $2, $3, $4) \
         RETURNING id, name, description, is_default, created_at, updated_at",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(payload.description.unwrap_or_default().trim().to_string())
    .bind(payload.is_default.unwrap_or(false))
    .fetch_one(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(row) => row,
        Err(error) => return handle_app_error(error),
    };
    match map_view_row(&row) {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a DNS view (fails with 409 Conflict if zones exist in this view).
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/dns/views/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "DNS view id")),
    responses((status = 204, description = "DNS view deleted")),
)]
pub async fn delete_dns_view(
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
    let zone_count: i64 =
        match sqlx::query_scalar("SELECT COUNT(*) FROM inventory_dns_zone WHERE view_id = $1")
            .bind(id)
            .fetch_one(&state.db_pool)
            .await
            .map_err(classify_sqlx_error_owned)
        {
            Ok(c) => c,
            Err(error) => return handle_app_error(error),
        };
    if zone_count > 0 {
        return handle_app_error(AppError::Conflict(format!(
            "cannot delete DNS view {id}: still contains {zone_count} zone(s)"
        )));
    }
    let res = match sqlx::query("DELETE FROM inventory_dns_view WHERE id = $1")
        .bind(id)
        .execute(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    if res.rows_affected() == 0 {
        return handle_app_error(AppError::NotFound("DNS view not found".to_string()));
    }
    StatusCode::NO_CONTENT.into_response()
}

/// List DNS zones.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/dns/zones",
    tag = "inventory",
    params(DnsZoneListQuery),
    responses((status = 200, description = "DNS zones listed", body = DnsZoneListResponse)),
)]
pub async fn list_dns_zones(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<DnsZoneListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_access(&state, &request_context, Action::Read, ResourceType::Inventory).await
    {
        return handle_app_error(error);
    }
    let mut builder = QueryBuilder::<Postgres>::new(
        "SELECT id, view_id, name, normalized_name, status, default_ttl, description, comments, \
                created_at, updated_at \
           FROM inventory_dns_zone WHERE 1 = 1",
    );
    if let Some(view_id) = query.view_id {
        builder.push(" AND view_id = ").push_bind(view_id);
    }
    if let Some(status) = query.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        builder.push(" AND status = ").push_bind(status.to_ascii_lowercase());
    }
    builder.push(" ORDER BY normalized_name ASC, id ASC");
    let rows = match builder
        .build()
        .fetch_all(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(rows) => rows,
        Err(error) => return handle_app_error(error),
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        match map_zone_row(row) {
            Ok(item) => items.push(item),
            Err(error) => return handle_app_error(error),
        }
    }
    let total = items.len() as i64;
    (StatusCode::OK, Json(DnsZoneListResponse { items, total })).into_response()
}

/// Create a DNS zone inside a view (same zone name allowed across distinct views).
#[utoipa::path(
    post,
    path = "/api/v1/inventory/dns/zones",
    tag = "inventory",
    request_body = DnsZonePayload,
    responses((status = 201, description = "DNS zone created", body = DnsZoneEntry)),
)]
pub async fn create_dns_zone(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<DnsZonePayload>,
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
    let normalized = match normalize_dns_name(&payload.name) {
        Ok(n) => n,
        Err(error) => return handle_app_error(error),
    };
    let status = payload
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("active")
        .to_ascii_lowercase();
    if !DNS_ZONE_STATUSES.contains(&status.as_str()) {
        return handle_app_error(AppError::Validation(format!(
            "invalid DNS zone status `{status}`"
        )));
    }
    let default_ttl = payload.default_ttl.unwrap_or(3600);
    if !(60..=86400).contains(&default_ttl) {
        return handle_app_error(AppError::Validation(
            "default_ttl must be between 60 and 86400 seconds".to_string(),
        ));
    }
    let row = match sqlx::query(
        "INSERT INTO inventory_dns_zone ( \
             id, view_id, name, normalized_name, status, default_ttl, description, comments \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         RETURNING id, view_id, name, normalized_name, status, default_ttl, description, comments, \
                   created_at, updated_at",
    )
    .bind(Uuid::now_v7())
    .bind(payload.view_id)
    .bind(payload.name.trim())
    .bind(normalized)
    .bind(status)
    .bind(default_ttl)
    .bind(payload.description.unwrap_or_default().trim().to_string())
    .bind(payload.comments.unwrap_or_default().trim().to_string())
    .fetch_one(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(row) => row,
        Err(error) => return handle_app_error(error),
    };
    match map_zone_row(&row) {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a DNS zone. Rejects nonempty zone deletion with 409 Conflict (`PIP-438`).
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/dns/zones/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "DNS zone id")),
    responses((status = 204, description = "DNS zone deleted")),
)]
pub async fn delete_dns_zone(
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
    let rec_count: i64 =
        match sqlx::query_scalar("SELECT COUNT(*) FROM inventory_dns_record WHERE zone_id = $1")
            .bind(id)
            .fetch_one(&state.db_pool)
            .await
            .map_err(classify_sqlx_error_owned)
        {
            Ok(c) => c,
            Err(error) => return handle_app_error(error),
        };
    if rec_count > 0 {
        return handle_app_error(AppError::Conflict(format!(
            "cannot delete nonempty DNS zone {id}: contains {rec_count} record(s)"
        )));
    }
    let res = match sqlx::query("DELETE FROM inventory_dns_zone WHERE id = $1")
        .bind(id)
        .execute(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    if res.rows_affected() == 0 {
        return handle_app_error(AppError::NotFound("DNS zone not found".to_string()));
    }
    StatusCode::NO_CONTENT.into_response()
}

/// List DNS records.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/dns/records",
    tag = "inventory",
    params(DnsRecordListQuery),
    responses((status = 200, description = "DNS records listed", body = DnsRecordListResponse)),
)]
pub async fn list_dns_records(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<DnsRecordListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_access(&state, &request_context, Action::Read, ResourceType::Inventory).await
    {
        return handle_app_error(error);
    }
    let mut builder = QueryBuilder::<Postgres>::new(
        "SELECT r.id, r.zone_id, r.name, r.fqdn, r.record_type, \
                COALESCE(host(ip.address), r.value) AS value, \
                COALESCE(host(ip.address), r.normalized_value) AS normalized_value, \
                r.ip_address_id, r.ttl, r.status, r.description, r.created_at, r.updated_at \
           FROM inventory_dns_record r \
           LEFT JOIN ipam_ipaddress ip ON ip.id = r.ip_address_id \
          WHERE 1 = 1",
    );
    if let Some(zone_id) = query.zone_id {
        builder.push(" AND r.zone_id = ").push_bind(zone_id);
    }
    if let Some(rtype) = query
        .record_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        builder
            .push(" AND r.record_type = ")
            .push_bind(rtype.to_ascii_uppercase());
    }
    if let Some(ip_id) = query.ip_address_id {
        builder.push(" AND r.ip_address_id = ").push_bind(ip_id);
    }
    builder.push(" ORDER BY r.fqdn ASC, r.record_type ASC, r.id ASC");
    let rows = match builder
        .build()
        .fetch_all(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(rows) => rows,
        Err(error) => return handle_app_error(error),
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        match map_record_row(row) {
            Ok(item) => items.push(item),
            Err(error) => return handle_app_error(error),
        }
    }
    let total = items.len() as i64;
    (StatusCode::OK, Json(DnsRecordListResponse { items, total })).into_response()
}

/// Create a DNS record (A, AAAA, CNAME, PTR) enforcing zone membership,
/// RR-type family validation, TTL bounds, and CNAME exclusivity (`PIP-437`).
#[utoipa::path(
    post,
    path = "/api/v1/inventory/dns/records",
    tag = "inventory",
    request_body = DnsRecordPayload,
    responses((status = 201, description = "DNS record created", body = DnsRecordEntry)),
)]
pub async fn create_dns_record(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<DnsRecordPayload>,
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

    let rtype = payload.record_type.trim().to_ascii_uppercase();
    if !DNS_RECORD_TYPES.contains(&rtype.as_str()) {
        return handle_app_error(AppError::Validation(format!(
            "unsupported record_type `{rtype}`; expected A, AAAA, CNAME, or PTR"
        )));
    }
    let status = payload
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("active")
        .to_ascii_lowercase();
    if !DNS_RECORD_STATUSES.contains(&status.as_str()) {
        return handle_app_error(AppError::Validation(format!(
            "invalid DNS record status `{status}`"
        )));
    }
    if let Some(ttl) = payload.ttl
        && !(60..=86400).contains(&ttl)
    {
        return handle_app_error(AppError::Validation(
            "ttl must be between 60 and 86400 seconds".to_string(),
        ));
    }
    let normalized_value = match normalize_dns_record_value(&rtype, &payload.value) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };

    let mut tx = match state.db_pool.begin().await.map_err(classify_sqlx_error_owned) {
        Ok(tx) => tx,
        Err(error) => return handle_app_error(error),
    };
    let (effective_value, effective_normalized) = if let Some(ip_id) = payload.ip_address_id {
        if rtype != "A" && rtype != "AAAA" {
            return handle_app_error(AppError::Validation(format!(
                "ip_address_id may only be linked to A or AAAA records, not `{rtype}`"
            )));
        }
        let ip_row = match sqlx::query(
            "SELECT host(address) AS ip_host, family(address) AS ip_family \
               FROM ipam_ipaddress WHERE id = $1 FOR SHARE",
        )
        .bind(ip_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(classify_sqlx_error_owned)
        {
            Ok(Some(r)) => r,
            Ok(None) => {
                return handle_app_error(AppError::Validation(format!(
                    "linked ip_address_id {ip_id} does not exist"
                )));
            }
            Err(error) => return handle_app_error(error),
        };
        let ip_host: String = match ip_row.try_get("ip_host") {
            Ok(v) => v,
            Err(e) => return handle_app_error(AppError::Database(e.to_string())),
        };
        let ip_family: i32 = match ip_row.try_get("ip_family") {
            Ok(v) => v,
            Err(e) => return handle_app_error(AppError::Database(e.to_string())),
        };
        if (rtype == "A" && ip_family != 4) || (rtype == "AAAA" && ip_family != 6) {
            return handle_app_error(AppError::Validation(format!(
                "linked IP {ip_id} is IPv{ip_family}, incompatible with `{rtype}` record"
            )));
        }
        let norm = match normalize_dns_record_value(&rtype, &ip_host) {
            Ok(v) => v,
            Err(error) => return handle_app_error(error),
        };
        (ip_host, norm)
    } else {
        (payload.value.trim().to_string(), normalized_value)
    };
    let zone_fqdn: Option<String> = match sqlx::query_scalar(
        "SELECT normalized_name FROM inventory_dns_zone WHERE id = $1 FOR SHARE",
    )
    .bind(payload.zone_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let Some(zone_fqdn) = zone_fqdn else {
        return handle_app_error(AppError::Validation(format!(
            "DNS zone {} does not exist",
            payload.zone_id
        )));
    };
    let fqdn = match resolve_record_fqdn(&payload.name, &zone_fqdn) {
        Ok(f) => f,
        Err(error) => return handle_app_error(error),
    };

    // CNAME exclusivity: CNAME cannot coexist with any other record at the same (zone_id, fqdn).
    let existing_types: Vec<String> = match sqlx::query_scalar(
        "SELECT DISTINCT record_type FROM inventory_dns_record \
          WHERE zone_id = $1 AND fqdn = $2 FOR UPDATE",
    )
    .bind(payload.zone_id)
    .bind(&fqdn)
    .fetch_all(&mut *tx)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    if (rtype == "CNAME" && !existing_types.is_empty())
        || existing_types.iter().any(|t| t == "CNAME")
    {
        return handle_app_error(AppError::Conflict(format!(
            "CNAME exclusivity conflict at `{fqdn}`: CNAME cannot coexist with other records"
        )));
    }

    let row = match sqlx::query(
        "INSERT INTO inventory_dns_record ( \
             id, zone_id, name, fqdn, record_type, value, normalized_value, \
             ip_address_id, ttl, status, description \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
         RETURNING id, zone_id, name, fqdn, record_type, value, normalized_value, \
                   ip_address_id, ttl, status, description, created_at, updated_at",
    )
    .bind(Uuid::now_v7())
    .bind(payload.zone_id)
    .bind(payload.name.trim())
    .bind(fqdn)
    .bind(rtype)
    .bind(effective_value)
    .bind(effective_normalized)
    .bind(payload.ip_address_id)
    .bind(payload.ttl)
    .bind(status)
    .bind(payload.description.unwrap_or_default().trim().to_string())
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
    match map_record_row(&row) {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a DNS record.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/dns/records/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "DNS record id")),
    responses((status = 204, description = "DNS record deleted")),
)]
pub async fn delete_dns_record(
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
    let res = match sqlx::query("DELETE FROM inventory_dns_record WHERE id = $1")
        .bind(id)
        .execute(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    if res.rows_affected() == 0 {
        return handle_app_error(AppError::NotFound("DNS record not found".to_string()));
    }
    StatusCode::NO_CONTENT.into_response()
}

// ============================================================================
// Forward/Reverse DNS Plan with PTR (PIP-440)
// ============================================================================

/// Compute canonical reverse-DNS PTR owner FQDN for IPv4 (`in-addr.arpa`) or
/// IPv6 (`ip6.arpa`). Rejects unsupported RFC 2317 classless reverse zones.
pub fn compute_ptr_fqdn(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, d] = v4.octets();
            format!("{d}.{c}.{b}.{a}.in-addr.arpa")
        }
        IpAddr::V6(v6) => {
            let mut nibbles = Vec::with_capacity(32);
            for byte in v6.octets().iter().rev() {
                nibbles.push(format!("{:x}", byte & 0x0f));
                nibbles.push(format!("{:x}", (byte >> 4) & 0x0f));
            }
            format!("{}.ip6.arpa", nibbles.join("."))
        }
    }
}

pub fn validate_reverse_zone_scope(zone_fqdn: &str, ptr_fqdn: &str) -> Result<(), AppError> {
    if zone_fqdn.contains('/') {
        return Err(AppError::Validation(format!(
            "unsupported RFC 2317 classless reverse delegation zone `{zone_fqdn}`"
        )));
    }
    if !(zone_fqdn.ends_with(".in-addr.arpa")
        || zone_fqdn == "in-addr.arpa"
        || zone_fqdn.ends_with(".ip6.arpa")
        || zone_fqdn == "ip6.arpa")
    {
        return Err(AppError::Validation(format!(
            "zone `{zone_fqdn}` is not an in-addr.arpa / ip6.arpa reverse zone"
        )));
    }
    if ptr_fqdn != zone_fqdn && !ptr_fqdn.ends_with(&format!(".{zone_fqdn}")) {
        return Err(AppError::Validation(format!(
            "PTR `{ptr_fqdn}` does not belong to reverse zone `{zone_fqdn}`"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct DnsForwardReversePlanRequest {
    pub ip_address_id: Uuid,
    pub forward_zone_id: Uuid,
    pub name: String,
    #[serde(default)]
    pub reverse_zone_id: Option<Uuid>,
    #[serde(default)]
    pub ttl: Option<i32>,
    #[serde(default)]
    pub expected_plan_digest: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DnsPlanStep {
    pub kind: String,
    pub action: String,
    pub zone_id: Uuid,
    pub zone_name: String,
    pub fqdn: String,
    pub record_type: String,
    pub value: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DnsForwardReversePlanResponse {
    pub plan_digest: String,
    pub applied: bool,
    pub has_conflicts: bool,
    pub steps: Vec<DnsPlanStep>,
}

async fn compute_dns_plan_in_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    payload: &DnsForwardReversePlanRequest,
) -> Result<(String, bool, Vec<DnsPlanStep>, String, String), AppError> {
    if let Some(ttl) = payload.ttl
        && !(60..=86400).contains(&ttl)
    {
        return Err(AppError::Validation(
            "ttl must be between 60 and 86400 seconds".to_string(),
        ));
    }
    let ip_row = sqlx::query(
        "SELECT host(address) AS ip_host, family(address) AS ip_family \
           FROM ipam_ipaddress WHERE id = $1 FOR SHARE",
    )
    .bind(payload.ip_address_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(classify_sqlx_error_owned)?
    .ok_or_else(|| {
        AppError::Validation(format!("ip_address_id {} does not exist", payload.ip_address_id))
    })?;
    let ip_host: String = ip_row.try_get("ip_host")?;
    let ip_family: i32 = ip_row.try_get("ip_family")?;
    let ip_addr: IpAddr = ip_host
        .parse()
        .map_err(|_| AppError::Database(format!("invalid IP address `{ip_host}`")))?;
    let forward_type = if ip_family == 6 { "AAAA" } else { "A" };

    let fwd_zone_name: String = sqlx::query_scalar(
        "SELECT normalized_name FROM inventory_dns_zone WHERE id = $1 FOR SHARE",
    )
    .bind(payload.forward_zone_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(classify_sqlx_error_owned)?
    .ok_or_else(|| {
        AppError::Validation(format!(
            "forward_zone_id {} does not exist",
            payload.forward_zone_id
        ))
    })?;
    let fwd_fqdn = resolve_record_fqdn(&payload.name, &fwd_zone_name)?;
    let fwd_norm = normalize_dns_record_value(forward_type, &ip_host)?;

    let mut steps = Vec::new();
    let mut has_conflicts = false;

    let existing_fwd: Vec<(String, String)> = sqlx::query(
        "SELECT record_type, normalized_value FROM inventory_dns_record \
          WHERE zone_id = $1 AND fqdn = $2 FOR SHARE",
    )
    .bind(payload.forward_zone_id)
    .bind(&fwd_fqdn)
    .fetch_all(&mut **tx)
    .await
    .map_err(classify_sqlx_error_owned)?
    .into_iter()
    .filter_map(|r| Some((r.try_get("record_type").ok()?, r.try_get("normalized_value").ok()?)))
    .collect();

    let (fwd_action, fwd_detail) = if existing_fwd.iter().any(|(t, _)| t == "CNAME") {
        has_conflicts = true;
        (
            "conflict",
            format!("existing CNAME at `{fwd_fqdn}` blocks {forward_type} creation"),
        )
    } else if existing_fwd
        .iter()
        .any(|(t, v)| t == forward_type && v == &fwd_norm)
    {
        ("reuse", "matching forward record already exists".to_string())
    } else {
        ("create", "will create linked forward record".to_string())
    };
    steps.push(DnsPlanStep {
        kind: "forward".to_string(),
        action: fwd_action.to_string(),
        zone_id: payload.forward_zone_id,
        zone_name: fwd_zone_name.clone(),
        fqdn: fwd_fqdn.clone(),
        record_type: forward_type.to_string(),
        value: ip_host.clone(),
        detail: fwd_detail,
    });

    if let Some(rev_zone_id) = payload.reverse_zone_id {
        let rev_zone_name: String = sqlx::query_scalar(
            "SELECT normalized_name FROM inventory_dns_zone WHERE id = $1 FOR SHARE",
        )
        .bind(rev_zone_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?
        .ok_or_else(|| {
            AppError::Validation(format!("reverse_zone_id {rev_zone_id} does not exist"))
        })?;
        let ptr_fqdn = compute_ptr_fqdn(ip_addr);
        validate_reverse_zone_scope(&rev_zone_name, &ptr_fqdn)?;
        let existing_ptr: Vec<String> = sqlx::query_scalar(
            "SELECT normalized_value FROM inventory_dns_record \
              WHERE zone_id = $1 AND fqdn = $2 AND record_type = 'PTR' FOR SHARE",
        )
        .bind(rev_zone_id)
        .bind(&ptr_fqdn)
        .fetch_all(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?;

        let (ptr_action, ptr_detail) = if existing_ptr.iter().any(|v| v == &fwd_fqdn) {
            ("reuse", "matching PTR record already exists".to_string())
        } else if !existing_ptr.is_empty() {
            has_conflicts = true;
            (
                "conflict",
                format!(
                    "existing PTR at `{ptr_fqdn}` points to `{}`; manual records are never auto-deleted",
                    existing_ptr.join(", ")
                ),
            )
        } else {
            ("create", "will create PTR record".to_string())
        };
        steps.push(DnsPlanStep {
            kind: "reverse".to_string(),
            action: ptr_action.to_string(),
            zone_id: rev_zone_id,
            zone_name: rev_zone_name,
            fqdn: ptr_fqdn,
            record_type: "PTR".to_string(),
            value: fwd_fqdn.clone(),
            detail: ptr_detail,
        });
    }

    let digest_input = serde_json::to_vec(&steps).unwrap_or_default();
    let plan_digest = hex::encode(Sha256::digest(digest_input));
    Ok((plan_digest, has_conflicts, steps, fwd_norm, fwd_fqdn))
}

/// Preview forward/reverse DNS plan (A/AAAA + PTR) with zero writes (`PIP-440`).
#[utoipa::path(
    post,
    path = "/api/v1/inventory/dns/plan/preview",
    tag = "inventory",
    request_body = DnsForwardReversePlanRequest,
    responses((status = 200, description = "DNS plan preview", body = DnsForwardReversePlanResponse)),
)]
pub async fn preview_dns_plan(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<DnsForwardReversePlanRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_access(&state, &request_context, Action::Read, ResourceType::Inventory).await
    {
        return handle_app_error(error);
    }
    let mut tx = match state.db_pool.begin().await.map_err(classify_sqlx_error_owned) {
        Ok(tx) => tx,
        Err(error) => return handle_app_error(error),
    };
    let (plan_digest, has_conflicts, steps, _, _) =
        match compute_dns_plan_in_tx(&mut tx, &payload).await {
            Ok(v) => v,
            Err(error) => return handle_app_error(error),
        };
    let _ = tx.rollback().await;
    (
        StatusCode::OK,
        Json(DnsForwardReversePlanResponse {
            plan_digest,
            applied: false,
            has_conflicts,
            steps,
        }),
    )
        .into_response()
}

/// Apply a verified forward/reverse DNS plan atomically with drift guard (`PIP-440`).
#[utoipa::path(
    post,
    path = "/api/v1/inventory/dns/plan/apply",
    tag = "inventory",
    request_body = DnsForwardReversePlanRequest,
    responses((status = 200, description = "DNS plan applied", body = DnsForwardReversePlanResponse)),
)]
pub async fn apply_dns_plan(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<DnsForwardReversePlanRequest>,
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
    let mut tx = match state.db_pool.begin().await.map_err(classify_sqlx_error_owned) {
        Ok(tx) => tx,
        Err(error) => return handle_app_error(error),
    };
    let (plan_digest, has_conflicts, steps, fwd_norm, fwd_fqdn) =
        match compute_dns_plan_in_tx(&mut tx, &payload).await {
            Ok(v) => v,
            Err(error) => return handle_app_error(error),
        };
    if let Some(expected) = payload.expected_plan_digest.as_deref()
        && expected != plan_digest
    {
        return handle_app_error(AppError::Conflict(
            "DNS plan drift detected: inventory state changed since preview".to_string(),
        ));
    }
    if has_conflicts {
        return handle_app_error(AppError::Conflict(
            "DNS plan has unresolved conflicts; resolve them before apply".to_string(),
        ));
    }

    for step in &steps {
        if step.action != "create" {
            continue;
        }
        let (ip_link, norm_val) = if step.kind == "forward" {
            (Some(payload.ip_address_id), fwd_norm.clone())
        } else {
            (None, fwd_fqdn.clone())
        };
        if let Err(error) = sqlx::query(
            "INSERT INTO inventory_dns_record ( \
                 id, zone_id, name, fqdn, record_type, value, normalized_value, \
                 ip_address_id, ttl, status, description \
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'active', '') \
             ON CONFLICT (zone_id, fqdn, record_type, normalized_value) DO NOTHING",
        )
        .bind(Uuid::now_v7())
        .bind(step.zone_id)
        .bind(&step.fqdn)
        .bind(&step.fqdn)
        .bind(&step.record_type)
        .bind(&step.value)
        .bind(norm_val)
        .bind(ip_link)
        .bind(payload.ttl)
        .execute(&mut *tx)
        .await
        .map_err(classify_sqlx_error_owned)
        {
            return handle_app_error(error);
        }
    }

    if let Err(error) = tx.commit().await.map_err(classify_sqlx_error_owned) {
        return handle_app_error(error);
    }
    (
        StatusCode::OK,
        Json(DnsForwardReversePlanResponse {
            plan_digest,
            applied: true,
            has_conflicts: false,
            steps,
        }),
    )
        .into_response()
}

// ============================================================================
// DNS Model Preflight / Import (PIP-441) and Deterministic Export (PIP-442)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DnsModelExportRecord {
    pub view: String,
    pub zone: String,
    pub name: String,
    pub record_type: String,
    pub value: String,
    #[serde(default)]
    pub ip_address_id: Option<Uuid>,
    #[serde(default)]
    pub ttl: Option<i32>,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DnsModelSnapshot {
    pub views: Vec<String>,
    pub zones: Vec<(String, String)>,
    pub records: Vec<DnsModelExportRecord>,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct DnsImportRequest {
    pub records: Vec<DnsModelExportRecord>,
    #[serde(default)]
    pub expected_plan_digest: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DnsImportRowPlan {
    pub row_index: usize,
    pub action: String,
    pub view: String,
    pub zone: String,
    pub fqdn: Option<String>,
    pub record_type: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DnsImportResponse {
    pub plan_digest: String,
    pub applied: bool,
    pub has_errors: bool,
    pub rows: Vec<DnsImportRowPlan>,
}

/// Deterministic permission-aware DNS model export (`PIP-442`).
#[utoipa::path(
    get,
    path = "/api/v1/inventory/dns/export",
    tag = "inventory",
    responses((status = 200, description = "Deterministic DNS model export", body = DnsModelSnapshot)),
)]
pub async fn export_dns_model(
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

    let views: Vec<String> = match sqlx::query_scalar(
        "SELECT name FROM inventory_dns_view ORDER BY name ASC, id ASC",
    )
    .fetch_all(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };

    let zone_rows = match sqlx::query(
        "SELECT v.name AS view_name, z.normalized_name AS zone_name \
           FROM inventory_dns_zone z \
           JOIN inventory_dns_view v ON v.id = z.view_id \
          ORDER BY v.name ASC, z.normalized_name ASC",
    )
    .fetch_all(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    let zones: Vec<(String, String)> = zone_rows
        .iter()
        .filter_map(|r| Some((r.try_get("view_name").ok()?, r.try_get("zone_name").ok()?)))
        .collect();

    let rec_rows = match sqlx::query(
        "SELECT v.name AS view_name, z.normalized_name AS zone_name, r.name, r.record_type, \
                COALESCE(host(ip.address), r.value) AS value, r.ip_address_id, r.ttl, r.status \
           FROM inventory_dns_record r \
           JOIN inventory_dns_zone z ON z.id = r.zone_id \
           JOIN inventory_dns_view v ON v.id = z.view_id \
           LEFT JOIN ipam_ipaddress ip ON ip.id = r.ip_address_id \
          ORDER BY v.name ASC, z.normalized_name ASC, r.fqdn ASC, r.record_type ASC, r.normalized_value ASC",
    )
    .fetch_all(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(r) => r,
        Err(error) => return handle_app_error(error),
    };
    let mut records = Vec::with_capacity(rec_rows.len());
    for row in &rec_rows {
        records.push(DnsModelExportRecord {
            view: row.try_get("view_name").unwrap_or_default(),
            zone: row.try_get("zone_name").unwrap_or_default(),
            name: row.try_get("name").unwrap_or_default(),
            record_type: row.try_get("record_type").unwrap_or_default(),
            value: row.try_get("value").unwrap_or_default(),
            ip_address_id: row.try_get("ip_address_id").unwrap_or(None),
            ttl: row.try_get("ttl").unwrap_or(None),
            status: row.try_get("status").ok(),
        });
    }

    let payload_bytes = serde_json::to_vec(&(&views, &zones, &records)).unwrap_or_default();
    let sha256 = hex::encode(Sha256::digest(payload_bytes));

    (
        StatusCode::OK,
        Json(DnsModelSnapshot {
            views,
            zones,
            records,
            sha256,
        }),
    )
        .into_response()
}

async fn plan_dns_import_in_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    records: &[DnsModelExportRecord],
) -> Result<(String, bool, Vec<DnsImportRowPlan>), AppError> {
    let mut rows = Vec::with_capacity(records.len());
    let mut has_errors = false;

    for (idx, item) in records.iter().enumerate() {
        let rtype = item.record_type.trim().to_ascii_uppercase();
        if !DNS_RECORD_TYPES.contains(&rtype.as_str()) {
            has_errors = true;
            rows.push(DnsImportRowPlan {
                row_index: idx,
                action: "unsupported_type".to_string(),
                view: item.view.clone(),
                zone: item.zone.clone(),
                fqdn: None,
                record_type: rtype,
                detail: "unsupported RR type; expected A, AAAA, CNAME, or PTR".to_string(),
            });
            continue;
        }
        let zone_norm = match normalize_dns_name(&item.zone) {
            Ok(z) => z,
            Err(err) => {
                has_errors = true;
                rows.push(DnsImportRowPlan {
                    row_index: idx,
                    action: "conflict".to_string(),
                    view: item.view.clone(),
                    zone: item.zone.clone(),
                    fqdn: None,
                    record_type: rtype,
                    detail: err.to_string(),
                });
                continue;
            }
        };
        let fqdn = match resolve_record_fqdn(&item.name, &zone_norm) {
            Ok(f) => f,
            Err(err) => {
                has_errors = true;
                rows.push(DnsImportRowPlan {
                    row_index: idx,
                    action: "conflict".to_string(),
                    view: item.view.clone(),
                    zone: zone_norm,
                    fqdn: None,
                    record_type: rtype,
                    detail: err.to_string(),
                });
                continue;
            }
        };
        let norm_val = match normalize_dns_record_value(&rtype, &item.value) {
            Ok(v) => v,
            Err(err) => {
                has_errors = true;
                rows.push(DnsImportRowPlan {
                    row_index: idx,
                    action: "conflict".to_string(),
                    view: item.view.clone(),
                    zone: zone_norm,
                    fqdn: Some(fqdn),
                    record_type: rtype,
                    detail: err.to_string(),
                });
                continue;
            }
        };

        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT r.id \
               FROM inventory_dns_record r \
               JOIN inventory_dns_zone z ON z.id = r.zone_id \
               JOIN inventory_dns_view v ON v.id = z.view_id \
              WHERE v.name = $1 AND z.normalized_name = $2 \
                AND r.fqdn = $3 AND r.record_type = $4 AND r.normalized_value = $5",
        )
        .bind(item.view.trim())
        .bind(&zone_norm)
        .bind(&fqdn)
        .bind(&rtype)
        .bind(&norm_val)
        .fetch_optional(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?;

        let (action, detail) = if existing.is_some() {
            ("unchanged", "identical record already exists".to_string())
        } else {
            ("create", "will create record (creating view/zone if absent)".to_string())
        };
        rows.push(DnsImportRowPlan {
            row_index: idx,
            action: action.to_string(),
            view: item.view.trim().to_string(),
            zone: zone_norm,
            fqdn: Some(fqdn),
            record_type: rtype,
            detail,
        });
    }

    let digest_bytes = serde_json::to_vec(&rows).unwrap_or_default();
    let plan_digest = hex::encode(Sha256::digest(digest_bytes));
    Ok((plan_digest, has_errors, rows))
}

/// Preflight DNS model import with zero writes (`PIP-441`).
#[utoipa::path(
    post,
    path = "/api/v1/inventory/dns/import/preview",
    tag = "inventory",
    request_body = DnsImportRequest,
    responses((status = 200, description = "DNS import preflight plan", body = DnsImportResponse)),
)]
pub async fn preview_dns_import(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<DnsImportRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_access(&state, &request_context, Action::Read, ResourceType::Inventory).await
    {
        return handle_app_error(error);
    }
    let mut tx = match state.db_pool.begin().await.map_err(classify_sqlx_error_owned) {
        Ok(tx) => tx,
        Err(error) => return handle_app_error(error),
    };
    let (plan_digest, has_errors, rows) =
        match plan_dns_import_in_tx(&mut tx, &payload.records).await {
            Ok(v) => v,
            Err(error) => return handle_app_error(error),
        };
    let _ = tx.rollback().await;
    (
        StatusCode::OK,
        Json(DnsImportResponse {
            plan_digest,
            applied: false,
            has_errors,
            rows,
        }),
    )
        .into_response()
}

/// Apply a preflighted DNS model import atomically with digest drift guard (`PIP-441`).
#[utoipa::path(
    post,
    path = "/api/v1/inventory/dns/import/apply",
    tag = "inventory",
    request_body = DnsImportRequest,
    responses((status = 200, description = "DNS import applied", body = DnsImportResponse)),
)]
pub async fn apply_dns_import(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<DnsImportRequest>,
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
    let mut tx = match state.db_pool.begin().await.map_err(classify_sqlx_error_owned) {
        Ok(tx) => tx,
        Err(error) => return handle_app_error(error),
    };
    let (plan_digest, has_errors, rows) =
        match plan_dns_import_in_tx(&mut tx, &payload.records).await {
            Ok(v) => v,
            Err(error) => return handle_app_error(error),
        };
    if let Some(expected) = payload.expected_plan_digest.as_deref()
        && expected != plan_digest
    {
        return handle_app_error(AppError::Conflict(
            "DNS import drift detected: target state changed since preview".to_string(),
        ));
    }
    if has_errors {
        return handle_app_error(AppError::Validation(
            "DNS import contains validation errors or unsupported RR types".to_string(),
        ));
    }

    for (row, item) in rows.iter().zip(payload.records.iter()) {
        if row.action != "create" {
            continue;
        }
        let view_id: Uuid = match sqlx::query_scalar(
            "INSERT INTO inventory_dns_view (id, name, description, is_default) \
             VALUES ($1, $2, '', false) \
             ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name \
             RETURNING id",
        )
        .bind(Uuid::now_v7())
        .bind(&row.view)
        .fetch_one(&mut *tx)
        .await
        .map_err(classify_sqlx_error_owned)
        {
            Ok(id) => id,
            Err(error) => return handle_app_error(error),
        };

        let zone_id: Uuid = match sqlx::query_scalar(
            "INSERT INTO inventory_dns_zone (id, view_id, name, normalized_name) \
             VALUES ($1, $2, $3, $3) \
             ON CONFLICT (view_id, normalized_name) DO UPDATE SET name = EXCLUDED.name \
             RETURNING id",
        )
        .bind(Uuid::now_v7())
        .bind(view_id)
        .bind(&row.zone)
        .fetch_one(&mut *tx)
        .await
        .map_err(classify_sqlx_error_owned)
        {
            Ok(id) => id,
            Err(error) => return handle_app_error(error),
        };

        let fqdn = row.fqdn.as_deref().unwrap_or(&row.zone);
        let norm_val = match normalize_dns_record_value(&row.record_type, &item.value) {
            Ok(v) => v,
            Err(error) => return handle_app_error(error),
        };
        if let Err(error) = sqlx::query(
            "INSERT INTO inventory_dns_record ( \
                 id, zone_id, name, fqdn, record_type, value, normalized_value, \
                 ip_address_id, ttl, status, description \
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'active', '') \
             ON CONFLICT (zone_id, fqdn, record_type, normalized_value) DO NOTHING",
        )
        .bind(Uuid::now_v7())
        .bind(zone_id)
        .bind(item.name.trim())
        .bind(fqdn)
        .bind(&row.record_type)
        .bind(item.value.trim())
        .bind(norm_val)
        .bind(item.ip_address_id)
        .bind(item.ttl)
        .execute(&mut *tx)
        .await
        .map_err(classify_sqlx_error_owned)
        {
            return handle_app_error(error);
        }
    }

    if let Err(error) = tx.commit().await.map_err(classify_sqlx_error_owned) {
        return handle_app_error(error);
    }
    (
        StatusCode::OK,
        Json(DnsImportResponse {
            plan_digest,
            applied: true,
            has_errors: false,
            rows,
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_dns_names_and_enforces_zone_membership() {
        assert_eq!(normalize_dns_name("Example.COM.").unwrap(), "example.com");
        assert!(normalize_dns_name("-bad.example.com").is_err());

        assert_eq!(
            resolve_record_fqdn("@", "example.com").unwrap(),
            "example.com"
        );
        assert_eq!(
            resolve_record_fqdn("www", "example.com").unwrap(),
            "www.example.com"
        );
        assert_eq!(
            resolve_record_fqdn("api.example.com.", "example.com").unwrap(),
            "api.example.com"
        );
        assert!(resolve_record_fqdn("evil.other.org.", "example.com").is_err());
    }

    #[test]
    fn validates_rr_types_and_family_mismatch() {
        assert_eq!(
            normalize_dns_record_value("A", "192.0.2.10").unwrap(),
            "192.0.2.10"
        );
        assert!(normalize_dns_record_value("A", "2001:db8::1").is_err());
        assert_eq!(
            normalize_dns_record_value("AAAA", "2001:0db8::0001").unwrap(),
            "2001:db8::1"
        );
        assert!(normalize_dns_record_value("AAAA", "192.0.2.10").is_err());
        assert_eq!(
            normalize_dns_record_value("CNAME", "Target.Example.COM.").unwrap(),
            "target.example.com"
        );
    }

    #[test]
    fn computes_ipv4_and_ipv6_ptr_fqdns_and_rejects_rfc2317() {
        let v4_ptr = compute_ptr_fqdn("192.0.2.10".parse().unwrap());
        assert_eq!(v4_ptr, "10.2.0.192.in-addr.arpa");
        assert!(validate_reverse_zone_scope("2.0.192.in-addr.arpa", &v4_ptr).is_ok());
        assert!(validate_reverse_zone_scope("0/26.2.0.192.in-addr.arpa", &v4_ptr).is_err());
        assert!(validate_reverse_zone_scope("example.com", &v4_ptr).is_err());

        let v6_ptr = compute_ptr_fqdn("2001:db8::1".parse().unwrap());
        assert!(v6_ptr.ends_with(".8.b.d.0.1.0.0.2.ip6.arpa"));
        assert!(validate_reverse_zone_scope("8.b.d.0.1.0.0.2.ip6.arpa", &v6_ptr).is_ok());
    }
}
