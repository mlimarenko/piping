//! Cohesive inventory BGP session owner (`inventory_bgp_session`) supporting
//! explicit `static` (`remote_ip_id`) and `listen_prefix` (`remote_prefix_id`)
//! modes with ASN/IPAM/host references and address-family consistency
//! (`PIP-445`, `PIP-446`).

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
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

pub const BGP_SESSION_STATUSES: &[&str] = &["draft", "active", "disabled"];
pub const BGP_SESSION_MODES: &[&str] = &["static", "listen_prefix"];
pub const BGP_ADDRESS_FAMILIES: &[&str] = &["ipv4_unicast", "ipv6_unicast"];

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct BgpSessionEntry {
    pub id: Uuid,
    pub name: String,
    pub status: String,
    pub mode: String,
    pub address_family: String,
    pub local_device_id: Option<Uuid>,
    pub local_vm_id: Option<Uuid>,
    pub local_asn_id: Uuid,
    pub remote_asn_id: Uuid,
    pub local_ip_id: Uuid,
    pub remote_ip_id: Option<Uuid>,
    pub remote_prefix_id: Option<Uuid>,
    pub description: String,
    pub comments: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BgpSessionListResponse {
    pub items: Vec<BgpSessionEntry>,
    pub total: i64,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct BgpSessionListQuery {
    pub mode: Option<String>,
    pub status: Option<String>,
    pub address_family: Option<String>,
    pub local_device_id: Option<Uuid>,
    pub local_vm_id: Option<Uuid>,
    pub asn_id: Option<Uuid>,
    pub ip_id: Option<Uuid>,
    pub remote_prefix_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct BgpSessionPayload {
    pub name: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub address_family: Option<String>,
    #[serde(default)]
    pub local_device_id: Option<Uuid>,
    #[serde(default)]
    pub local_vm_id: Option<Uuid>,
    pub local_asn_id: Uuid,
    pub remote_asn_id: Uuid,
    pub local_ip_id: Uuid,
    #[serde(default)]
    pub remote_ip_id: Option<Uuid>,
    #[serde(default)]
    pub remote_prefix_id: Option<Uuid>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub comments: Option<String>,
}

pub struct ValidatedBgpSession {
    pub name: String,
    pub status: String,
    pub mode: String,
    pub address_family: String,
    pub local_device_id: Option<Uuid>,
    pub local_vm_id: Option<Uuid>,
    pub local_asn_id: Uuid,
    pub remote_asn_id: Uuid,
    pub local_ip_id: Uuid,
    pub remote_ip_id: Option<Uuid>,
    pub remote_prefix_id: Option<Uuid>,
    pub description: String,
    pub comments: String,
}

pub fn validate_bgp_session_payload(
    payload: &BgpSessionPayload,
) -> Result<ValidatedBgpSession, AppError> {
    let name = payload.name.trim();
    if name.is_empty() || name.len() > 128 {
        return Err(AppError::Validation(
            "name must be between 1 and 128 characters".to_string(),
        ));
    }
    let status = payload
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("active")
        .to_ascii_lowercase();
    if !BGP_SESSION_STATUSES.contains(&status.as_str()) {
        return Err(AppError::Validation(format!(
            "invalid BGP session status `{status}`; expected draft, active, or disabled"
        )));
    }
    let mode = payload
        .mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("static")
        .to_ascii_lowercase();
    if !BGP_SESSION_MODES.contains(&mode.as_str()) {
        return Err(AppError::Validation(format!(
            "invalid BGP session mode `{mode}`; expected static or listen_prefix"
        )));
    }
    let address_family = payload
        .address_family
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("ipv4_unicast")
        .to_ascii_lowercase();
    if !BGP_ADDRESS_FAMILIES.contains(&address_family.as_str()) {
        return Err(AppError::Validation(format!(
            "invalid address_family `{address_family}`; expected ipv4_unicast or ipv6_unicast"
        )));
    }

    if payload.local_device_id.is_some() == payload.local_vm_id.is_some() {
        return Err(AppError::Validation(
            "exactly one of local_device_id or local_vm_id must be set".to_string(),
        ));
    }

    match mode.as_str() {
        "static" => {
            if payload.remote_prefix_id.is_some() {
                return Err(AppError::Validation(
                    "remote_prefix_id cannot be set in static mode; choose either static (remote_ip_id) or listen_prefix (remote_prefix_id)".to_string(),
                ));
            }
            let Some(remote_ip_id) = payload.remote_ip_id else {
                return Err(AppError::Validation(
                    "remote_ip_id is required in static mode".to_string(),
                ));
            };
            if remote_ip_id == payload.local_ip_id {
                return Err(AppError::Validation(
                    "remote_ip_id must differ from local_ip_id".to_string(),
                ));
            }
        }
        "listen_prefix" => {
            if payload.remote_ip_id.is_some() {
                return Err(AppError::Validation(
                    "remote_ip_id cannot be set in listen_prefix mode; choose either static (remote_ip_id) or listen_prefix (remote_prefix_id)".to_string(),
                ));
            }
            if payload.remote_prefix_id.is_none() {
                return Err(AppError::Validation(
                    "remote_prefix_id is required in listen_prefix mode".to_string(),
                ));
            }
        }
        _ => unreachable!(),
    }

    Ok(ValidatedBgpSession {
        name: name.to_string(),
        status,
        mode,
        address_family,
        local_device_id: payload.local_device_id,
        local_vm_id: payload.local_vm_id,
        local_asn_id: payload.local_asn_id,
        remote_asn_id: payload.remote_asn_id,
        local_ip_id: payload.local_ip_id,
        remote_ip_id: payload.remote_ip_id,
        remote_prefix_id: payload.remote_prefix_id,
        description: payload.description.clone().unwrap_or_default(),
        comments: payload.comments.clone().unwrap_or_default(),
    })
}

/// Check that two IP/CIDR text values match the declared BGP address family
/// (`ipv4_unicast` -> IPv4, `ipv6_unicast` -> IPv6).
pub fn validate_bgp_address_family_match(
    address_family: &str,
    local_cidr: &str,
    remote_cidr: &str,
) -> Result<(), AppError> {
    let expected_v6 = address_family == "ipv6_unicast";
    let is_v6 = |cidr: &str| cidr.contains(':');
    if is_v6(local_cidr) != expected_v6 {
        return Err(AppError::Validation(format!(
            "local_ip `{local_cidr}` does not match address_family `{address_family}`"
        )));
    }
    if is_v6(remote_cidr) != expected_v6 {
        return Err(AppError::Validation(format!(
            "remote endpoint `{remote_cidr}` does not match address_family `{address_family}`"
        )));
    }
    Ok(())
}

async fn verify_endpoint_families(
    pool: &sqlx::PgPool,
    validated: &ValidatedBgpSession,
) -> Result<(), AppError> {
    let local_addr: Option<String> = sqlx::query_scalar(
        "SELECT host(address) FROM ipam_ipaddress WHERE id = $1",
    )
    .bind(validated.local_ip_id)
    .fetch_optional(pool)
    .await
    .map_err(classify_sqlx_error_owned)?;
    let local_addr = local_addr
        .ok_or_else(|| AppError::Validation("local_ip_id does not exist".to_string()))?;

    let remote_addr = if let Some(remote_ip_id) = validated.remote_ip_id {
        sqlx::query_scalar::<_, String>("SELECT host(address) FROM ipam_ipaddress WHERE id = $1")
            .bind(remote_ip_id)
            .fetch_optional(pool)
            .await
            .map_err(classify_sqlx_error_owned)?
            .ok_or_else(|| AppError::Validation("remote_ip_id does not exist".to_string()))?
    } else if let Some(remote_prefix_id) = validated.remote_prefix_id {
        sqlx::query_scalar::<_, String>("SELECT prefix::text FROM ipam_prefix WHERE id = $1")
            .bind(remote_prefix_id)
            .fetch_optional(pool)
            .await
            .map_err(classify_sqlx_error_owned)?
            .ok_or_else(|| AppError::Validation("remote_prefix_id does not exist".to_string()))?
    } else {
        return Err(AppError::Validation(
            "remote endpoint is required".to_string(),
        ));
    };

    validate_bgp_address_family_match(&validated.address_family, &local_addr, &remote_addr)
}

fn map_bgp_session_row(row: &sqlx::postgres::PgRow) -> Result<BgpSessionEntry, AppError> {
    let created_at: DateTime<Utc> = row
        .try_get("created_at")
        .map_err(classify_sqlx_error_owned)?;
    let updated_at: DateTime<Utc> = row
        .try_get("updated_at")
        .map_err(classify_sqlx_error_owned)?;
    Ok(BgpSessionEntry {
        id: row.try_get("id").map_err(classify_sqlx_error_owned)?,
        name: row.try_get("name").map_err(classify_sqlx_error_owned)?,
        status: row.try_get("status").map_err(classify_sqlx_error_owned)?,
        mode: row.try_get("mode").map_err(classify_sqlx_error_owned)?,
        address_family: row
            .try_get("address_family")
            .map_err(classify_sqlx_error_owned)?,
        local_device_id: row.try_get("local_device_id").ok(),
        local_vm_id: row.try_get("local_vm_id").ok(),
        local_asn_id: row
            .try_get("local_asn_id")
            .map_err(classify_sqlx_error_owned)?,
        remote_asn_id: row
            .try_get("remote_asn_id")
            .map_err(classify_sqlx_error_owned)?,
        local_ip_id: row
            .try_get("local_ip_id")
            .map_err(classify_sqlx_error_owned)?,
        remote_ip_id: row.try_get("remote_ip_id").ok(),
        remote_prefix_id: row.try_get("remote_prefix_id").ok(),
        description: row
            .try_get("description")
            .map_err(classify_sqlx_error_owned)?,
        comments: row.try_get("comments").map_err(classify_sqlx_error_owned)?,
        created_at: created_at.to_rfc3339(),
        updated_at: updated_at.to_rfc3339(),
    })
}

const BGP_SESSION_SELECT: &str = r#"
    SELECT id, name, status, mode, address_family,
           local_device_id, local_vm_id, local_asn_id, remote_asn_id,
           local_ip_id, remote_ip_id, remote_prefix_id,
           description, comments, created_at, updated_at
    FROM inventory_bgp_session
"#;

/// List inventory BGP sessions.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/bgp-sessions",
    operation_id = "list_inventory_bgp_sessions",
    tag = "inventory",
    params(BgpSessionListQuery),
    responses(
        (status = 200, description = "BGP sessions", body = BgpSessionListResponse),
        (status = "4XX", description = "Rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn list_bgp_sessions(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<BgpSessionListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Read, ResourceType::Inventory).await {
        return handle_app_error(error);
    }
    let mut qb = QueryBuilder::<Postgres>::new(BGP_SESSION_SELECT);
    let mut has_where = false;
    let mut push_cond = |qb: &mut QueryBuilder<Postgres>| {
        if has_where {
            qb.push(" AND ");
        } else {
            qb.push(" WHERE ");
            has_where = true;
        }
    };
    if let Some(mode) = query.mode.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        push_cond(&mut qb);
        qb.push("mode = ").push_bind(mode.to_ascii_lowercase());
    }
    if let Some(status) = query.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        push_cond(&mut qb);
        qb.push("status = ").push_bind(status.to_ascii_lowercase());
    }
    if let Some(family) = query.address_family.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        push_cond(&mut qb);
        qb.push("address_family = ").push_bind(family.to_ascii_lowercase());
    }
    if let Some(dev_id) = query.local_device_id {
        push_cond(&mut qb);
        qb.push("local_device_id = ").push_bind(dev_id);
    }
    if let Some(vm_id) = query.local_vm_id {
        push_cond(&mut qb);
        qb.push("local_vm_id = ").push_bind(vm_id);
    }
    if let Some(asn_id) = query.asn_id {
        push_cond(&mut qb);
        qb.push("(local_asn_id = ").push_bind(asn_id).push(" OR remote_asn_id = ").push_bind(asn_id).push(")");
    }
    if let Some(ip_id) = query.ip_id {
        push_cond(&mut qb);
        qb.push("(local_ip_id = ").push_bind(ip_id).push(" OR remote_ip_id = ").push_bind(ip_id).push(")");
    }
    if let Some(prefix_id) = query.remote_prefix_id {
        push_cond(&mut qb);
        qb.push("remote_prefix_id = ").push_bind(prefix_id);
    }
    qb.push(" ORDER BY name ASC, id ASC");

    let rows = match qb
        .build()
        .fetch_all(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(rows) => rows,
        Err(error) => return handle_app_error(error),
    };
    let items = match rows.iter().map(map_bgp_session_row).collect::<Result<Vec<_>, _>>() {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };
    let total = items.len() as i64;
    (StatusCode::OK, Json(BgpSessionListResponse { items, total })).into_response()
}

/// Get one inventory BGP session.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/bgp-sessions/{id}",
    operation_id = "get_inventory_bgp_session",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "BGP session ID")),
    responses(
        (status = 200, description = "BGP session", body = BgpSessionEntry),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn get_bgp_session(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Read, ResourceType::Inventory).await {
        return handle_app_error(error);
    }
    let row = match sqlx::query(sqlx::AssertSqlSafe(format!("{BGP_SESSION_SELECT} WHERE id = $1")))
        .bind(id)
        .fetch_optional(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(Some(row)) => row,
        Ok(None) => return handle_app_error(AppError::NotFound("BGP session not found".into())),
        Err(error) => return handle_app_error(error),
    };
    match map_bgp_session_row(&row) {
        Ok(entry) => (StatusCode::OK, Json(entry)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Create an inventory BGP session (static or listen_prefix).
#[utoipa::path(
    post,
    path = "/api/v1/inventory/bgp-sessions",
    operation_id = "create_inventory_bgp_session",
    tag = "inventory",
    request_body = BgpSessionPayload,
    responses(
        (status = 201, description = "BGP session created", body = BgpSessionEntry),
        (status = "4XX", description = "Rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn create_bgp_session(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<BgpSessionPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Create, ResourceType::Inventory).await {
        return handle_app_error(error);
    }
    let validated = match validate_bgp_session_payload(&payload) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = verify_endpoint_families(&state.db_pool, &validated).await {
        return handle_app_error(error);
    }
    let row = match sqlx::query(
        r#"
        INSERT INTO inventory_bgp_session (
            name, status, mode, address_family,
            local_device_id, local_vm_id, local_asn_id, remote_asn_id,
            local_ip_id, remote_ip_id, remote_prefix_id,
            description, comments
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
        RETURNING id, name, status, mode, address_family,
                  local_device_id, local_vm_id, local_asn_id, remote_asn_id,
                  local_ip_id, remote_ip_id, remote_prefix_id,
                  description, comments, created_at, updated_at
        "#,
    )
    .bind(&validated.name)
    .bind(&validated.status)
    .bind(&validated.mode)
    .bind(&validated.address_family)
    .bind(validated.local_device_id)
    .bind(validated.local_vm_id)
    .bind(validated.local_asn_id)
    .bind(validated.remote_asn_id)
    .bind(validated.local_ip_id)
    .bind(validated.remote_ip_id)
    .bind(validated.remote_prefix_id)
    .bind(&validated.description)
    .bind(&validated.comments)
    .fetch_one(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(row) => row,
        Err(error) => return handle_app_error(error),
    };
    match map_bgp_session_row(&row) {
        Ok(entry) => (StatusCode::CREATED, Json(entry)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update an inventory BGP session (including atomic static <-> listen_prefix transitions).
#[utoipa::path(
    put,
    path = "/api/v1/inventory/bgp-sessions/{id}",
    operation_id = "update_inventory_bgp_session",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "BGP session ID")),
    request_body = BgpSessionPayload,
    responses(
        (status = 200, description = "BGP session updated", body = BgpSessionEntry),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn update_bgp_session(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<BgpSessionPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Update, ResourceType::Inventory).await {
        return handle_app_error(error);
    }
    let validated = match validate_bgp_session_payload(&payload) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = verify_endpoint_families(&state.db_pool, &validated).await {
        return handle_app_error(error);
    }
    let row = match sqlx::query(
        r#"
        UPDATE inventory_bgp_session
        SET name = $2, status = $3, mode = $4, address_family = $5,
            local_device_id = $6, local_vm_id = $7, local_asn_id = $8, remote_asn_id = $9,
            local_ip_id = $10, remote_ip_id = $11, remote_prefix_id = $12,
            description = $13, comments = $14, updated_at = now()
        WHERE id = $1
        RETURNING id, name, status, mode, address_family,
                  local_device_id, local_vm_id, local_asn_id, remote_asn_id,
                  local_ip_id, remote_ip_id, remote_prefix_id,
                  description, comments, created_at, updated_at
        "#,
    )
    .bind(id)
    .bind(&validated.name)
    .bind(&validated.status)
    .bind(&validated.mode)
    .bind(&validated.address_family)
    .bind(validated.local_device_id)
    .bind(validated.local_vm_id)
    .bind(validated.local_asn_id)
    .bind(validated.remote_asn_id)
    .bind(validated.local_ip_id)
    .bind(validated.remote_ip_id)
    .bind(validated.remote_prefix_id)
    .bind(&validated.description)
    .bind(&validated.comments)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)
    {
        Ok(Some(row)) => row,
        Ok(None) => return handle_app_error(AppError::NotFound("BGP session not found".into())),
        Err(error) => return handle_app_error(error),
    };
    match map_bgp_session_row(&row) {
        Ok(entry) => (StatusCode::OK, Json(entry)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete an inventory BGP session.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/bgp-sessions/{id}",
    operation_id = "delete_inventory_bgp_session",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "BGP session ID")),
    responses(
        (status = 204, description = "BGP session deleted"),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn delete_bgp_session(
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
    let result = match sqlx::query("DELETE FROM inventory_bgp_session WHERE id = $1")
        .bind(id)
        .execute(&state.db_pool)
        .await
        .map_err(classify_sqlx_error_owned)
    {
        Ok(res) => res,
        Err(error) => return handle_app_error(error),
    };
    if result.rows_affected() == 0 {
        return handle_app_error(AppError::NotFound("BGP session not found".into()));
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn static_payload() -> BgpSessionPayload {
        BgpSessionPayload {
            name: "ISP-A IPv4".into(),
            status: Some("active".into()),
            mode: Some("static".into()),
            address_family: Some("ipv4_unicast".into()),
            local_device_id: Some(Uuid::now_v7()),
            local_vm_id: None,
            local_asn_id: Uuid::now_v7(),
            remote_asn_id: Uuid::now_v7(),
            local_ip_id: Uuid::now_v7(),
            remote_ip_id: Some(Uuid::now_v7()),
            remote_prefix_id: None,
            description: None,
            comments: None,
        }
    }

    #[test]
    fn enforces_local_host_xor_and_static_listen_prefix_mutual_exclusion() {
        assert!(validate_bgp_session_payload(&static_payload()).is_ok());

        // Both device and VM rejected.
        let mut both_hosts = static_payload();
        both_hosts.local_vm_id = Some(Uuid::now_v7());
        assert!(validate_bgp_session_payload(&both_hosts).is_err());

        // Simultaneous remote_ip_id and remote_prefix_id rejected in both modes.
        let mut both_remotes = static_payload();
        both_remotes.remote_prefix_id = Some(Uuid::now_v7());
        assert!(validate_bgp_session_payload(&both_remotes).is_err());

        // Clean listen_prefix mode accepted.
        let mut listen = static_payload();
        listen.mode = Some("listen_prefix".into());
        listen.remote_ip_id = None;
        listen.remote_prefix_id = Some(Uuid::now_v7());
        assert!(validate_bgp_session_payload(&listen).is_ok());

        // listen_prefix without remote_prefix_id rejected.
        let mut listen_missing = listen;
        listen_missing.remote_prefix_id = None;
        assert!(validate_bgp_session_payload(&listen_missing).is_err());
    }

    #[test]
    fn enforces_address_family_consistency() {
        assert!(validate_bgp_address_family_match("ipv4_unicast", "192.0.2.1", "192.0.2.2").is_ok());
        assert!(validate_bgp_address_family_match("ipv4_unicast", "192.0.2.1", "198.51.100.0/24").is_ok());
        assert!(validate_bgp_address_family_match("ipv6_unicast", "2001:db8::1", "2001:db8::/48").is_ok());
        assert!(validate_bgp_address_family_match("ipv4_unicast", "192.0.2.1", "2001:db8::2").is_err());
        assert!(validate_bgp_address_family_match("ipv6_unicast", "192.0.2.1", "2001:db8::2").is_err());
    }
}
