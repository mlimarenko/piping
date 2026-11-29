//! Static monitoring target groups: external endpoints configured once and
//! rendered in Prometheus HTTP service discovery without inventory expansion.
//!
//! One group binds a set of bare `host`/`host:port` addresses to an exporter
//! profile plus group-level scheme, metrics path and job. Rendering never adds
//! host or inventory labels, so the number of emitted targets equals the number
//! of enabled configured endpoints.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr};

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::Action;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};

use super::discovery::ServiceDiscoveryTargetGroup;
use super::exporters::{normalize_exporter_slug, trim_non_empty, validate_assignment_scheme};
use super::helpers::{
    append_port, deduplicate_targets, is_valid_label_name, normalize_metrics_path, stable_label_key,
};
use super::repository::{self, MonitoringListFilter};
use super::*;

/// A group is a bounded list of endpoints: one request cannot create an
/// unbounded scrape set, and every member stays visible in the editor.
const MAX_STATIC_TARGETS_PER_GROUP: usize = 64;

const STATIC_TARGET_SOURCE: &str = "static_group";

/// Field-level validation error mapped to the REST validation envelope, so the
/// editor can point at the exact input.
fn field_error(field: &str, message: impl Into<String>) -> AppError {
    AppError::ValidationFields(std::collections::BTreeMap::from([(
        field.to_string(),
        message.into(),
    )]))
}

// ===========================================================================
// Request/response DTOs
// ===========================================================================

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct StaticTargetRequest {
    /// Bare `host` or `host:port`. No scheme, path, userinfo, query, fragment or
    /// whitespace; IPv6 literals are bracketed.
    pub address: String,
    /// Per-target label override (for example `job`, `cluster`, `component`).
    #[serde(default)]
    pub labels: Option<Value>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct StaticTargetGroupRequest {
    pub name: String,
    /// Normalised like an exporter slug; it becomes `piping_target_group`.
    pub slug: String,
    /// Existing `monitoring_exporter` id; its labels, default job and metrics
    /// defaults seed the group.
    pub exporter_id: Uuid,
    #[serde(default)]
    pub description: Option<String>,
    /// Owner of the external endpoints.
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub scheme: Option<String>,
    /// Appended to addresses that carry no port.
    #[serde(default)]
    pub default_port: Option<i32>,
    #[serde(default)]
    pub metrics_path: Option<String>,
    /// Overrides the exporter default job.
    #[serde(default)]
    pub job: Option<String>,
    #[serde(default)]
    pub labels: Option<Value>,
    #[serde(default)]
    pub enabled: Option<bool>,
    pub targets: Vec<StaticTargetRequest>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct StaticTargetItem {
    pub id: Uuid,
    pub address: String,
    pub labels: Value,
    pub enabled: bool,
    pub sort_order: i32,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct StaticTargetGroupItem {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub exporter_id: Uuid,
    pub exporter_slug: String,
    pub exporter_name: String,
    pub description: Option<String>,
    pub owner: Option<String>,
    pub scheme: String,
    pub default_port: Option<i32>,
    pub metrics_path: String,
    pub job: Option<String>,
    pub labels: Value,
    pub enabled: bool,
    pub targets_count: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct StaticTargetGroupDetail {
    pub group: StaticTargetGroupItem,
    pub targets: Vec<StaticTargetItem>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct StaticTargetGroupListResponse {
    pub items: Vec<StaticTargetGroupItem>,
    /// Total number of groups matching the filters, not the page length.
    pub total: i64,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct StaticTargetGroupListQuery {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub enabled: Option<String>,
    pub exporter_id: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct StaticTargetGroupPreviewResponse {
    /// Rendered Prometheus target groups, exactly as the service-discovery
    /// endpoints emit them.
    pub groups: Vec<ServiceDiscoveryTargetGroup>,
    pub targets_count: usize,
}

// ===========================================================================
// Validation
// ===========================================================================

struct ValidatedStaticTargetGroup {
    input: repository::StaticTargetGroupInput,
    targets: Vec<repository::StaticTargetInput>,
}

/// Labels whose meaning Piping owns: they identify the target source and never
/// come from operator configuration.
fn is_reserved_label(key: &str) -> bool {
    matches!(
        key,
        "__scheme__"
            | "__metrics_path__"
            | "piping_target_id"
            | "piping_target_kind"
            | "piping_target_address"
            | "piping_target_group"
            | "piping_target_group_id"
            | "piping_target_source"
            | "piping_job"
    ) || key.starts_with("piping_host_")
}

fn validate_labels(field: &str, labels: Option<Value>) -> Result<Value, AppError> {
    let Some(value) = labels else {
        return Ok(Value::Object(Map::new()));
    };
    let Value::Object(entries) = &value else {
        return Err(field_error(field, "must be a JSON object"));
    };
    for (key, entry) in entries {
        if !is_valid_label_name(key) {
            return Err(field_error(
                field,
                format!("label `{key}` must match [a-zA-Z_][a-zA-Z0-9_]*"),
            ));
        }
        if is_reserved_label(key) {
            return Err(field_error(
                field,
                format!("label `{key}` is reserved for Piping target identity labels"),
            ));
        }
        if !entry.is_string() {
            return Err(field_error(
                field,
                format!("label `{key}` must have a string value"),
            ));
        }
    }
    Ok(value)
}

/// Flatten a stored label object into Prometheus label pairs. Non-string values
/// and reserved keys from pre-validation data are skipped rather than emitted.
fn label_pairs(labels: &Value) -> HashMap<String, String> {
    labels
        .as_object()
        .map(|entries| {
            entries
                .iter()
                .filter(|(key, _)| !is_reserved_label(key))
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_port(value: &str, address: &str) -> Result<u16, AppError> {
    value
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(|| {
            field_error(
                "targets",
                format!("address `{address}` port must be a number between 1 and 65535"),
            )
        })
}

fn normalize_target_host(host: &str, address: &str) -> Result<String, AppError> {
    if host.parse::<Ipv4Addr>().is_ok() {
        return Ok(host.to_string());
    }

    let name = host.to_ascii_lowercase();
    let valid = !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|char| char.is_ascii_alphanumeric() || char == '-')
        });
    if !valid {
        return Err(field_error(
            "targets",
            format!("address `{address}` host must be an IP address or a DNS name"),
        ));
    }
    Ok(name)
}

/// Canonicalise one configured endpoint: bare `host`/`host:port`, lowercase
/// host, bracketed IPv6. Scheme, path, userinfo, query, fragment and whitespace
/// are rejected instead of silently repaired.
fn canonical_target_address(raw: &str) -> Result<String, AppError> {
    let address = raw.trim();
    if address.is_empty() {
        return Err(field_error("targets", "address must not be empty"));
    }
    if address.chars().any(char::is_whitespace) {
        return Err(field_error(
            "targets",
            format!("address `{address}` must not contain whitespace"),
        ));
    }
    if address.contains('@')
        || address.contains('/')
        || address.contains('?')
        || address.contains('#')
    {
        return Err(field_error(
            "targets",
            format!(
                "address `{address}` must be a bare host or host:port without scheme, path, userinfo, query or fragment"
            ),
        ));
    }

    if let Some(rest) = address.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Err(field_error(
                "targets",
                format!("address `{address}` must close its bracketed IPv6 host with `]`"),
            ));
        };
        if host.parse::<Ipv6Addr>().is_err() {
            return Err(field_error(
                "targets",
                format!("address `{address}` has an invalid IPv6 host"),
            ));
        }
        let port = match tail {
            "" => None,
            tail => {
                let Some(port) = tail.strip_prefix(':') else {
                    return Err(field_error(
                        "targets",
                        format!("address `{address}` has trailing text after its bracketed host"),
                    ));
                };
                Some(parse_port(port, address)?)
            }
        };
        let host = host.to_ascii_lowercase();
        return Ok(match port {
            Some(port) => format!("[{host}]:{port}"),
            None => format!("[{host}]"),
        });
    }

    if address.matches(':').count() > 1 {
        return Err(field_error(
            "targets",
            format!("address `{address}` must wrap an IPv6 host in brackets"),
        ));
    }
    if let Some((host, port)) = address.rsplit_once(':') {
        let host = normalize_target_host(host, address)?;
        let port = parse_port(port, address)?;
        return Ok(format!("{host}:{port}"));
    }
    normalize_target_host(address, address)
}

fn validate_targets(
    targets: Vec<StaticTargetRequest>,
) -> Result<Vec<repository::StaticTargetInput>, AppError> {
    if targets.is_empty() {
        return Err(field_error("targets", "must contain at least one address"));
    }
    if targets.len() > MAX_STATIC_TARGETS_PER_GROUP {
        return Err(field_error(
            "targets",
            format!("must contain at most {MAX_STATIC_TARGETS_PER_GROUP} addresses"),
        ));
    }

    let mut seen = HashSet::new();
    targets
        .into_iter()
        .enumerate()
        .map(|(index, target)| {
            let address = canonical_target_address(&target.address)?;
            if !seen.insert(address.clone()) {
                return Err(field_error(
                    "targets",
                    format!("contains duplicate address `{address}`"),
                ));
            }
            Ok(repository::StaticTargetInput {
                address,
                labels: validate_labels("targets.labels", target.labels)?,
                enabled: target.enabled.unwrap_or(true),
                sort_order: i32::try_from(index).unwrap_or(i32::MAX),
            })
        })
        .collect()
}

fn validate_static_target_group(
    payload: StaticTargetGroupRequest,
) -> Result<ValidatedStaticTargetGroup, AppError> {
    let name = trim_non_empty(Some(payload.name.as_str()))
        .ok_or_else(|| field_error("name", "must not be empty"))?;
    if name.len() > 255 {
        return Err(field_error("name", "must be at most 255 characters"));
    }
    let slug = normalize_exporter_slug(&payload.slug)
        .ok_or_else(|| field_error("slug", "must contain letters or digits"))?;
    let scheme = validate_assignment_scheme(payload.scheme.as_deref())?
        .unwrap_or_else(|| "http".to_string());
    if let Some(port) = payload.default_port
        && !(1..=65535).contains(&port)
    {
        return Err(field_error("default_port", "must be between 1 and 65535"));
    }
    let metrics_path = payload
        .metrics_path
        .as_deref()
        .map(normalize_metrics_path)
        .unwrap_or_else(|| "/metrics".to_string());
    let job = trim_non_empty(payload.job.as_deref());
    if job.as_deref().is_some_and(|job| job.len() > 128) {
        return Err(field_error("job", "must be at most 128 characters"));
    }

    Ok(ValidatedStaticTargetGroup {
        input: repository::StaticTargetGroupInput {
            name,
            slug,
            exporter_id: payload.exporter_id,
            description: trim_non_empty(payload.description.as_deref()),
            owner: trim_non_empty(payload.owner.as_deref()),
            scheme,
            default_port: payload.default_port,
            metrics_path,
            job,
            labels: validate_labels("labels", payload.labels)?,
            enabled: payload.enabled.unwrap_or(true),
        },
        targets: validate_targets(payload.targets)?,
    })
}

// ===========================================================================
// Rendering (shared by service discovery and preview)
// ===========================================================================

/// Emit one Prometheus target group per distinct label set. Targets keep the
/// configured address, gain the group default port when they carry none, and
/// carry no inventory labels.
pub(super) fn render_static_target_groups(
    groups: &[repository::StaticTargetGroupRender],
    dedup_targets: bool,
) -> Vec<ServiceDiscoveryTargetGroup> {
    let mut rendered: HashMap<String, ServiceDiscoveryTargetGroup> = HashMap::new();

    for group in groups {
        let base = static_group_base_labels(group);
        for target in &group.targets {
            let mut labels = base.clone();
            for (key, value) in label_pairs(&target.labels) {
                labels.insert(key, value);
            }
            // Group identity and scrape transport win over any stored
            // per-target label, so a target cannot escape its group.
            labels.insert("__scheme__".to_string(), group.scheme.clone());
            labels.insert("__metrics_path__".to_string(), group.metrics_path.clone());
            labels.insert("piping_target_group".to_string(), group.slug.clone());
            if let Some(id) = group.id {
                labels.insert("piping_target_group_id".to_string(), id.to_string());
            }
            labels.insert(
                "piping_target_source".to_string(),
                STATIC_TARGET_SOURCE.to_string(),
            );
            labels.insert("piping_target_address".to_string(), target.address.clone());
            // A per-target `job` override must keep the canonical piping_job
            // alias in step with it; the host pipeline does the same.
            if let Some(job) = labels.get("job").cloned() {
                labels.insert("piping_job".to_string(), job);
            }

            let target_value = static_target_value(&target.address, group.default_port);
            let key = stable_label_key(&labels);
            rendered
                .entry(key)
                .and_modify(|entry| entry.targets.push(target_value.clone()))
                .or_insert_with(|| ServiceDiscoveryTargetGroup {
                    targets: vec![target_value],
                    labels,
                });
        }
    }

    let mut groups = rendered.into_values().collect::<Vec<_>>();
    if dedup_targets {
        for group in &mut groups {
            deduplicate_targets(&mut group.targets);
        }
    }
    groups.sort_by(|left, right| {
        stable_label_key(&left.labels).cmp(&stable_label_key(&right.labels))
    });
    groups
}

fn static_group_base_labels(
    group: &repository::StaticTargetGroupRender,
) -> HashMap<String, String> {
    let mut labels = label_pairs(&group.exporter_labels);
    labels.extend(label_pairs(&group.labels));
    labels.insert("__scheme__".to_string(), group.scheme.clone());
    labels.insert("__metrics_path__".to_string(), group.metrics_path.clone());

    let job = group
        .job
        .clone()
        .filter(|job| !job.trim().is_empty())
        .unwrap_or_else(|| group.exporter_default_job.clone());
    if !job.trim().is_empty() {
        labels.insert("job".to_string(), job.clone());
        labels.insert("piping_job".to_string(), job);
    }

    labels.insert("piping_target_group".to_string(), group.slug.clone());
    if let Some(id) = group.id {
        labels.insert("piping_target_group_id".to_string(), id.to_string());
    }
    labels.insert(
        "piping_target_source".to_string(),
        STATIC_TARGET_SOURCE.to_string(),
    );
    labels
}

fn static_target_value(address: &str, default_port: Option<i32>) -> String {
    match default_port.and_then(|port| u16::try_from(port).ok()) {
        Some(port) => append_port(address, port),
        None => address.to_string(),
    }
}

// ===========================================================================
// Handlers
// ===========================================================================

fn static_target_group_item(record: repository::StaticTargetGroupRecord) -> StaticTargetGroupItem {
    StaticTargetGroupItem {
        id: record.id,
        name: record.name,
        slug: record.slug,
        exporter_id: record.exporter_id,
        exporter_slug: record.exporter_slug,
        exporter_name: record.exporter_name,
        description: record.description,
        owner: record.owner,
        scheme: record.scheme,
        default_port: record.default_port,
        metrics_path: record.metrics_path,
        job: record.job,
        labels: record.labels,
        enabled: record.enabled,
        targets_count: record.targets_count,
        created_at: record.created_at.to_rfc3339(),
        updated_at: record.updated_at.to_rfc3339(),
    }
}

fn static_target_item(record: repository::StaticTargetRecord) -> StaticTargetItem {
    StaticTargetItem {
        id: record.id,
        address: record.address,
        labels: record.labels,
        enabled: record.enabled,
        sort_order: record.sort_order,
    }
}

fn static_target_group_detail(
    record: repository::StaticTargetGroupRecord,
    targets: Vec<repository::StaticTargetRecord>,
) -> StaticTargetGroupDetail {
    StaticTargetGroupDetail {
        group: static_target_group_item(record),
        targets: targets.into_iter().map(static_target_item).collect(),
    }
}

fn static_target_group_list_filter(
    query: &StaticTargetGroupListQuery,
) -> Result<MonitoringListFilter, AppError> {
    MonitoringListFilter::from_params(
        repository::STATIC_TARGET_GROUP_COLUMNS,
        query.sort.as_deref(),
        query.order.as_deref(),
        &[
            ("enabled", query.enabled.as_deref()),
            ("exporter_id", query.exporter_id.as_deref()),
        ],
    )
}

/// List static target groups with their exporter and target count.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/static-target-groups",
    tag = "monitoring",
    params(StaticTargetGroupListQuery),
    responses(
        (status = 200, description = "Paged static target groups for externally hosted endpoints", body = StaticTargetGroupListResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn list_static_target_groups(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<StaticTargetGroupListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }

    let filter = match static_target_group_list_filter(&query) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let limit = clamp_limit(query.limit);
    let offset = clamp_offset(query.offset);

    match repository::list_static_target_groups(
        &state.db_pool,
        &filter,
        i64::from(limit),
        i64::from(offset),
    )
    .await
    {
        Ok((records, total)) => (
            StatusCode::OK,
            Json(StaticTargetGroupListResponse {
                items: records.into_iter().map(static_target_group_item).collect(),
                total,
                limit,
                offset,
            }),
        )
            .into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Get one static target group with its ordered targets.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/static-target-groups/{id}",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Static target group id")),
    responses(
        (status = 200, description = "Static target group with its ordered targets", body = StaticTargetGroupDetail),
        (status = 404, description = "Static target group not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn get_static_target_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }

    match repository::fetch_static_target_group(&state.db_pool, id).await {
        Ok(Some((record, targets))) => (
            StatusCode::OK,
            Json(static_target_group_detail(record, targets)),
        )
            .into_response(),
        Ok(None) => handle_app_error(AppError::NotFound(
            "Static target group not found".to_string(),
        )),
        Err(error) => handle_app_error(error),
    }
}

/// Create a static target group with its targets.
#[utoipa::path(
    post,
    path = "/api/v1/monitoring/static-target-groups",
    tag = "monitoring",
    request_body = StaticTargetGroupRequest,
    responses(
        (status = 201, description = "Static target group created", body = StaticTargetGroupDetail),
        (status = 400, description = "Validation error", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Monitoring exporter not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 409, description = "Static target group slug already exists", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn create_static_target_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<StaticTargetGroupRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Create).await
    {
        return handle_app_error(error);
    }

    let validated = match validate_static_target_group(payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = ensure_static_target_exporter(&state, validated.input.exporter_id).await {
        return handle_app_error(error);
    }

    match repository::create_static_target_group(
        &state.db_pool,
        &validated.input,
        &validated.targets,
    )
    .await
    {
        Ok((record, targets)) => (
            StatusCode::CREATED,
            Json(static_target_group_detail(record, targets)),
        )
            .into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Replace a static target group and its whole target list.
#[utoipa::path(
    put,
    path = "/api/v1/monitoring/static-target-groups/{id}",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Static target group id")),
    request_body = StaticTargetGroupRequest,
    responses(
        (status = 200, description = "Static target group replaced", body = StaticTargetGroupDetail),
        (status = 400, description = "Validation error", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Static target group or monitoring exporter not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 409, description = "Static target group slug already exists", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn update_static_target_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<StaticTargetGroupRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Update).await
    {
        return handle_app_error(error);
    }

    let validated = match validate_static_target_group(payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = ensure_static_target_exporter(&state, validated.input.exporter_id).await {
        return handle_app_error(error);
    }

    match repository::replace_static_target_group(
        &state.db_pool,
        id,
        &validated.input,
        &validated.targets,
    )
    .await
    {
        Ok(Some((record, targets))) => (
            StatusCode::OK,
            Json(static_target_group_detail(record, targets)),
        )
            .into_response(),
        Ok(None) => handle_app_error(AppError::NotFound(
            "Static target group not found".to_string(),
        )),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a static target group and its targets.
#[utoipa::path(
    delete,
    path = "/api/v1/monitoring/static-target-groups/{id}",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Static target group id")),
    responses(
        (status = 204, description = "Static target group deleted"),
        (status = 404, description = "Static target group not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn delete_static_target_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Delete).await
    {
        return handle_app_error(error);
    }

    match repository::delete_static_target_group(&state.db_pool, id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => handle_app_error(AppError::NotFound(
            "Static target group not found".to_string(),
        )),
        Err(error) => handle_app_error(error),
    }
}

/// Validate a draft group and return the Prometheus targets it would render.
#[utoipa::path(
    post,
    path = "/api/v1/monitoring/static-target-groups/preview",
    tag = "monitoring",
    request_body = StaticTargetGroupRequest,
    responses(
        (status = 200, description = "Rendered target groups for the draft; nothing is written", body = StaticTargetGroupPreviewResponse),
        (status = 400, description = "Validation error", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Monitoring exporter not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn preview_static_target_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<StaticTargetGroupRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }

    let validated = match validate_static_target_group(payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let exporter =
        match repository::fetch_exporter_by_id(&state.db_pool, validated.input.exporter_id).await {
            Ok(Some(exporter)) => exporter,
            Ok(None) => {
                return handle_app_error(AppError::NotFound(
                    "Monitoring exporter not found".to_string(),
                ));
            }
            Err(error) => return handle_app_error(error),
        };

    let draft = repository::StaticTargetGroupRender {
        id: None,
        slug: validated.input.slug.clone(),
        scheme: validated.input.scheme.clone(),
        metrics_path: validated.input.metrics_path.clone(),
        job: validated.input.job.clone(),
        default_port: validated.input.default_port,
        labels: validated.input.labels.clone(),
        exporter_labels: exporter.labels,
        exporter_default_job: exporter.default_job,
        targets: validated
            .targets
            .iter()
            .filter(|target| target.enabled)
            .map(|target| repository::StaticTargetRender {
                address: target.address.clone(),
                labels: target.labels.clone(),
            })
            .collect(),
    };

    let groups = render_static_target_groups(&[draft], true);
    let targets_count = groups.iter().map(|group| group.targets.len()).sum();
    (
        StatusCode::OK,
        Json(StaticTargetGroupPreviewResponse {
            groups,
            targets_count,
        }),
    )
        .into_response()
}

async fn ensure_static_target_exporter(
    state: &AppState,
    exporter_id: Uuid,
) -> Result<(), AppError> {
    match repository::fetch_exporter_by_id(&state.db_pool, exporter_id).await? {
        Some(_) => Ok(()),
        None => Err(AppError::NotFound(
            "Monitoring exporter not found".to_string(),
        )),
    }
}

// ===========================================================================
// Explicit-target assignment classification & migration planner (PIP-263)
// ===========================================================================

/// Legacy assignment row that still carries an explicit `target` override.
#[derive(Debug, Clone, PartialEq)]
pub struct ExplicitTargetAssignmentCandidate {
    pub assignment_id: Uuid,
    pub scope_type: String,
    pub profile_slug: String,
    pub profile_name: String,
    pub exporter_id: Uuid,
    pub exporter_default_job: String,
    pub scheme: String,
    pub metrics_path: String,
    pub default_port: Option<i32>,
    pub job: Option<String>,
    pub labels: Value,
    pub target: String,
    pub enabled: bool,
}

/// Deterministic classification of one explicit-target assignment row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplicitTargetClassification {
    /// Valid external endpoint converted into a static target group member.
    ConvertibleToStaticGroup {
        group_slug: String,
        canonical_target: String,
    },
    /// Same `(canonical_target, effective_job)` already planned in this batch;
    /// skipped so migration never emits duplicate scrape targets.
    DuplicateEndpoint {
        canonical_target: String,
        job: String,
    },
    /// Cannot be safely converted without operator repair.
    RejectedInvalidTarget { reason: String },
}

/// Result of classifying every explicit-target assignment candidate and
/// assembling deduplicated static target group payloads.
#[derive(Debug, Clone)]
pub struct ExplicitTargetMigrationPlan {
    pub classifications: Vec<(Uuid, ExplicitTargetClassification)>,
    pub groups: Vec<StaticTargetGroupRequest>,
}

/// Classify every legacy explicit-target assignment and build deduplicated
/// `StaticTargetGroupRequest` payloads ready for `/api/v1/monitoring/static-target-groups`.
///
/// Grouping key is `(profile_slug, exporter_id, scheme, metrics_path, job)` so
/// related external endpoints (such as the 8 Istio/NodePort endpoints from
/// PIP-15/OPS-515) land in one static target group without host expansion or
/// duplicate `(target, job)` pairs.
pub fn plan_explicit_target_migration(
    candidates: &[ExplicitTargetAssignmentCandidate],
) -> ExplicitTargetMigrationPlan {
    let mut classifications = Vec::with_capacity(candidates.len());
    let mut seen_endpoints: HashSet<(String, String)> = HashSet::new();
    let mut group_order: Vec<(String, Uuid, String, String, Option<String>)> = Vec::new();
    let mut groups_by_key: HashMap<
        (String, Uuid, String, String, Option<String>),
        StaticTargetGroupRequest,
    > = HashMap::new();

    for candidate in candidates {
        let canonical = match canonical_target_address(&candidate.target) {
            Ok(value) => value,
            Err(error) => {
                classifications.push((
                    candidate.assignment_id,
                    ExplicitTargetClassification::RejectedInvalidTarget {
                        reason: error.to_string(),
                    },
                ));
                continue;
            }
        };
        let scheme = match validate_assignment_scheme(Some(&candidate.scheme)) {
            Ok(Some(value)) => value,
            Ok(None) => "http".to_string(),
            Err(error) => {
                classifications.push((
                    candidate.assignment_id,
                    ExplicitTargetClassification::RejectedInvalidTarget {
                        reason: error.to_string(),
                    },
                ));
                continue;
            }
        };
        let metrics_path = normalize_metrics_path(&candidate.metrics_path);
        let effective_job = trim_non_empty(candidate.job.as_deref())
            .unwrap_or_else(|| candidate.exporter_default_job.clone());
        let emitted_target = static_target_value(&canonical, candidate.default_port);

        if !seen_endpoints.insert((emitted_target.clone(), effective_job.clone())) {
            classifications.push((
                candidate.assignment_id,
                ExplicitTargetClassification::DuplicateEndpoint {
                    canonical_target: emitted_target,
                    job: effective_job,
                },
            ));
            continue;
        }

        let group_slug = normalize_exporter_slug(&candidate.profile_slug)
            .unwrap_or_else(|| format!("migrated-{}", candidate.exporter_id.simple()));
        let key = (
            group_slug.clone(),
            candidate.exporter_id,
            scheme.clone(),
            metrics_path.clone(),
            candidate.job.clone(),
        );
        let entry = groups_by_key.entry(key.clone()).or_insert_with(|| {
            group_order.push(key);
            StaticTargetGroupRequest {
                name: candidate.profile_name.clone(),
                slug: group_slug.clone(),
                exporter_id: candidate.exporter_id,
                description: Some(format!(
                    "Migrated from explicit-target assignments ({})",
                    candidate.profile_slug
                )),
                owner: None,
                scheme: Some(scheme),
                default_port: candidate.default_port,
                metrics_path: Some(metrics_path),
                job: candidate.job.clone(),
                labels: Some(candidate.labels.clone()),
                enabled: Some(true),
                targets: Vec::new(),
            }
        });
        entry.targets.push(StaticTargetRequest {
            address: canonical.clone(),
            labels: None,
            enabled: Some(candidate.enabled),
        });
        classifications.push((
            candidate.assignment_id,
            ExplicitTargetClassification::ConvertibleToStaticGroup {
                group_slug,
                canonical_target: emitted_target,
            },
        ));
    }

    let groups = group_order
        .into_iter()
        .filter_map(|key| groups_by_key.remove(&key))
        .collect();

    ExplicitTargetMigrationPlan {
        classifications,
        groups,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Golden PIP-15/OPS-515 migration verification:
    /// 8 external Istio/NodePort endpoints + 1 duplicate + 1 invalid URL.
    /// Every row is classified deterministically, the converted static group
    /// passes canonical validation, and Prometheus HTTP SD renders exactly
    /// 8 unique targets with preserved labels and zero inventory host expansion.
    #[test]
    fn golden_pip15_ops515_explicit_target_migration_produces_exact_sd_without_host_expansion() {
        let exporter_id = Uuid::from_u128(0x2630_0001);
        let istio_endpoints = [
            "10.20.0.10:15020",
            "10.20.0.11:15020",
            "10.20.0.12:15020",
            "10.20.0.13:15020",
            "10.20.0.14:15020",
            "10.20.0.15:15020",
            "10.20.0.16:15020",
            "10.20.0.17:15020",
        ];

        let mut candidates: Vec<ExplicitTargetAssignmentCandidate> = istio_endpoints
            .iter()
            .enumerate()
            .map(|(index, addr)| ExplicitTargetAssignmentCandidate {
                assignment_id: Uuid::from_u128(100 + index as u128),
                scope_type: "role".to_string(),
                profile_slug: "istio-mesh-external".to_string(),
                profile_name: "Istio Mesh External".to_string(),
                exporter_id,
                exporter_default_job: "istio-mesh".to_string(),
                scheme: "http".to_string(),
                metrics_path: "/stats/prometheus".to_string(),
                default_port: Some(15020),
                job: Some("istio-mesh".to_string()),
                labels: serde_json::json!({
                    "cluster": "prod",
                    "component": "istio-proxy"
                }),
                target: (*addr).to_string(),
                enabled: true,
            })
            .collect();

        // Duplicate of the first endpoint (without port, resolved via default_port 15020).
        let duplicate_id = Uuid::from_u128(201);
        candidates.push(ExplicitTargetAssignmentCandidate {
            assignment_id: duplicate_id,
            scope_type: "global".to_string(),
            profile_slug: "istio-mesh-external".to_string(),
            profile_name: "Istio Mesh External".to_string(),
            exporter_id,
            exporter_default_job: "istio-mesh".to_string(),
            scheme: "http".to_string(),
            metrics_path: "/stats/prometheus".to_string(),
            default_port: Some(15020),
            job: Some("istio-mesh".to_string()),
            labels: serde_json::json!({ "cluster": "prod" }),
            target: "10.20.0.10".to_string(),
            enabled: true,
        });

        // Invalid explicit target carrying a URL scheme/path.
        let invalid_id = Uuid::from_u128(202);
        candidates.push(ExplicitTargetAssignmentCandidate {
            assignment_id: invalid_id,
            scope_type: "site".to_string(),
            profile_slug: "istio-mesh-external".to_string(),
            profile_name: "Istio Mesh External".to_string(),
            exporter_id,
            exporter_default_job: "istio-mesh".to_string(),
            scheme: "http".to_string(),
            metrics_path: "/stats/prometheus".to_string(),
            default_port: Some(15020),
            job: Some("istio-mesh".to_string()),
            labels: serde_json::json!({}),
            target: "http://10.20.0.18:15020/stats/prometheus".to_string(),
            enabled: true,
        });

        let plan = plan_explicit_target_migration(&candidates);
        assert_eq!(plan.classifications.len(), 10);
        assert_eq!(
            plan.classifications
                .iter()
                .filter(|(_, c)| matches!(
                    c,
                    ExplicitTargetClassification::ConvertibleToStaticGroup { .. }
                ))
                .count(),
            8
        );
        assert_eq!(
            plan.classifications
                .iter()
                .find(|(id, _)| *id == duplicate_id)
                .map(|(_, c)| c),
            Some(&ExplicitTargetClassification::DuplicateEndpoint {
                canonical_target: "10.20.0.10:15020".to_string(),
                job: "istio-mesh".to_string(),
            })
        );
        assert!(matches!(
            plan.classifications
                .iter()
                .find(|(id, _)| *id == invalid_id)
                .map(|(_, c)| c),
            Some(ExplicitTargetClassification::RejectedInvalidTarget { .. })
        ));

        assert_eq!(plan.groups.len(), 1);
        let validated =
            validate_static_target_group(plan.groups[0].clone()).expect("valid migrated group");
        assert_eq!(validated.targets.len(), 8);

        let render_input = repository::StaticTargetGroupRender {
            id: Some(Uuid::from_u128(0x2630_9999)),
            slug: validated.input.slug,
            scheme: validated.input.scheme,
            metrics_path: validated.input.metrics_path,
            job: validated.input.job,
            default_port: validated.input.default_port,
            labels: validated.input.labels,
            exporter_labels: serde_json::json!({ "exporter": "istio" }),
            exporter_default_job: "istio-mesh".to_string(),
            targets: validated
                .targets
                .into_iter()
                .filter(|t| t.enabled)
                .map(|t| repository::StaticTargetRender {
                    address: t.address,
                    labels: t.labels,
                })
                .collect(),
        };

        let sd_groups = render_static_target_groups(&[render_input], true);
        let emitted_targets: Vec<String> = sd_groups
            .iter()
            .flat_map(|group| group.targets.iter().cloned())
            .collect();
        let unique_targets: BTreeSet<String> = emitted_targets.iter().cloned().collect();
        let expected_targets: BTreeSet<String> =
            istio_endpoints.iter().map(|s| (*s).to_string()).collect();

        // Exact 8 unique targets: no host multiplication, no duplicates.
        assert_eq!(emitted_targets.len(), 8);
        assert_eq!(unique_targets, expected_targets);

        for group in &sd_groups {
            assert_eq!(
                group.labels.get("__scheme__").map(String::as_str),
                Some("http")
            );
            assert_eq!(
                group.labels.get("__metrics_path__").map(String::as_str),
                Some("/stats/prometheus")
            );
            assert_eq!(
                group.labels.get("job").map(String::as_str),
                Some("istio-mesh")
            );
            assert_eq!(
                group.labels.get("piping_job").map(String::as_str),
                Some("istio-mesh")
            );
            assert_eq!(
                group.labels.get("piping_target_group").map(String::as_str),
                Some("istio-mesh-external")
            );
            assert_eq!(
                group.labels.get("piping_target_source").map(String::as_str),
                Some("static_group")
            );
            assert_eq!(
                group.labels.get("cluster").map(String::as_str),
                Some("prod")
            );
            assert_eq!(
                group.labels.get("component").map(String::as_str),
                Some("istio-proxy")
            );
            assert_eq!(
                group.labels.get("exporter").map(String::as_str),
                Some("istio")
            );
            // Zero inventory host labels leak into static external groups.
            assert!(!group.labels.contains_key("piping_host_id"));
            assert!(!group.labels.contains_key("piping_host_name"));
            assert!(!group.labels.contains_key("piping_role"));
        }
    }
}
