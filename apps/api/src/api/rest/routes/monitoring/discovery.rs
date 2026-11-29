//! Machine discovery snapshots and permission-scoped monitoring previews.

use super::*;

use std::collections::{HashMap, HashSet};

use axum::{
    Extension, Json,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::api::middleware::error::handle_app_error;
use crate::api::rest::envelope_extractors::{Path, Query};
use crate::app::AppState;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::{DiscoveryHostFilters, IP_ADDRESS_DISCOVERY_KIND};
use piping_inventory_domain::inventory::infrastructure::persistence::DiscoveryRepository;
use piping_inventory_domain::observability::metrics;

use super::coverage::{CoverageReasonTotalsResponse, MonitoringCandidateResolution};
use super::discovery_cache::{DiscoverySnapshot, discovery_cache_key};
use super::helpers::{
    append_port, bare_ip_address, deduplicate_targets, first_non_empty,
    is_monitoring_request_authorized, is_service_discovery_request_authorized,
    normalize_metrics_path, normalize_string, parse_extra_labels, parse_group_fields,
    parse_grouping_mode, parse_kind_filter, parse_target_source, stable_label_key,
};
use crate::api::connection_target_visibility::{
    ConnectionTargetVisibility, resolve_connection_target_visibility, resolve_discovery_visibility,
};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::request_context::build_request_context;
use crate::contexts::config::domain::MonitoringSdLabelGroups;
use piping_inventory_domain::inventory::domain::DiscoveryVisibility;

use piping_monitoring::application::coverage::{CoverageReason, DiscoveryTargetBlock};
use piping_monitoring::application::{
    CoverageReasonTotals, alert_cache_generation, discovery_hosts_from_rows,
    enrich_hosts_with_monitoring_on, prometheus_compatible_settings_query_url, read_host_states,
    redacted_url, resolve_metric_query_source,
};
use piping_monitoring::domain::source::{
    zabbix_envelope_sample_times, zabbix_max_age_seconds,
};
use piping_monitoring::domain::{
    DiscoveryHost, HostAlert, LatestMetricSourceInfo, MonitoringMetricDescriptor,
    MonitoringQuerySourceConfig, MonitoringScrapeConfig, ResolvedMetricQuerySource,
    descriptor_source_type, is_prometheus_compatible_source_type, is_zabbix_source_type,
    render_host_metric_query, source_type_matches_descriptor,
};
use piping_monitoring::infrastructure::persistence as monitoring_persistence;
use piping_monitoring::infrastructure::providers::{
    fetch_latest_prometheus_metric_for_host, fetch_latest_zabbix_metric, metric_query_http_client,
};

#[derive(Debug, Default, Deserialize)]
pub struct MonitoringAuthQuery {
    pub token: Option<String>,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ServiceDiscoveryQuery {
    pub token: Option<String>,
    /// Candidate kind: `all` (every targetable object, services and explicitly
    /// assigned addresses included), `device` (also `devices`),
    /// `virtual_machine` (also `virtual-machines`, `virtual_machines`, `vm`,
    /// `vms`), `service` or `ip_address`. Any other value is rejected, so a
    /// service or address kind has no plural or NetBox spelling.
    pub kind: Option<String>,
    /// Target source: `address` (also `ip`, the default), `name` (also
    /// `hostname`), `id` (also `uuid`), `interface_addresses` (also
    /// `interfaces`) or `tunnel_addresses` (also `tunnels`). An `ip_address`
    /// row publishes only its own bare address, its own `dns_name` or its own
    /// id, so interface and tunnel expansion is refused instead of resolving
    /// another record.
    pub target: Option<String>,
    /// Request-level fallback port for host targets. A `service` or
    /// `ip_address` target uses only the port its effective assignment
    /// declares (the profile item's port, else the exporter's `default_port`);
    /// this value never supplies, replaces or removes it.
    pub port: Option<u16>,
    /// Appends the effective port to host targets. A `service` or `ip_address`
    /// target always uses its declared assignment port and ignores this flag,
    /// so it can neither add nor remove that port.
    pub with_port: Option<bool>,
    pub scheme: Option<String>,
    pub metrics_path: Option<String>,
    pub job: Option<String>,
    pub device_job: Option<String>,
    pub vm_job: Option<String>,
    /// Grouping mode: `none`, `single` or `all` renders one group for the whole
    /// fleet; an omitted value keeps per-target grouping and field grouping
    /// uses `kind`, `site`, `tenant`, `role` or `status`. One group is refused
    /// with 400 when an `ip_address` target is in the rendered set, because it
    /// would erase the IP/VRF identity.
    pub group_by: Option<String>,
    pub site_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub status: Option<String>,
    pub site_status: Option<String>,
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub dedup: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_string_vec")]
    pub label: Vec<String>,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct LatestMetricsQuery {
    /// Repeated textual query selection. Used for unpersisted descriptors and
    /// explicit API calls only; it must name a distinct configured metric.
    #[serde(default, deserialize_with = "deserialize_string_vec")]
    pub query: Vec<String>,
    /// Repeated persistent metric identity. Authoritative when present; an id
    /// that is not configured for the requested scope is rejected instead of
    /// falling back to `query`.
    #[serde(default)]
    pub metric_query_id: Vec<Uuid>,
    pub target_id: Option<Uuid>,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct HostLabelsQuery {
    /// Host ids (repeated) whose cached list labels are requested.
    #[serde(default)]
    pub host_id: Vec<Uuid>,
}

pub(crate) fn parse_service_discovery_query(
    raw_query: Option<String>,
) -> Result<ServiceDiscoveryQuery, AppError> {
    let params = parse_repeated_query_params(raw_query);
    Ok(ServiceDiscoveryQuery {
        token: query_scalar(&params, "token"),
        kind: query_scalar(&params, "kind"),
        target: query_scalar(&params, "target"),
        port: parse_optional_query_param(&params, "port")?,
        with_port: parse_optional_query_param(&params, "with_port")?,
        scheme: query_scalar(&params, "scheme"),
        metrics_path: query_scalar(&params, "metrics_path"),
        job: query_scalar(&params, "job"),
        device_job: query_scalar(&params, "device_job"),
        vm_job: query_scalar(&params, "vm_job"),
        group_by: query_scalar(&params, "group_by"),
        site_id: parse_optional_query_param(&params, "site_id")?,
        tenant_id: parse_optional_query_param(&params, "tenant_id")?,
        role_id: parse_optional_query_param(&params, "role_id")?,
        status: query_scalar(&params, "status"),
        site_status: query_scalar(&params, "site_status"),
        search: query_scalar(&params, "search"),
        limit: parse_optional_query_param(&params, "limit")?,
        offset: parse_optional_query_param(&params, "offset")?,
        dedup: parse_optional_query_param(&params, "dedup")?,
        label: query_values(&params, "label"),
    })
}

pub(crate) fn parse_latest_metrics_query(
    raw_query: Option<String>,
) -> Result<LatestMetricsQuery, AppError> {
    let params = parse_repeated_query_params(raw_query);
    Ok(LatestMetricsQuery {
        query: query_values(&params, "query"),
        metric_query_id: parse_repeated_uuid_query_param(&params, "metric_query_id")?,
        target_id: parse_optional_query_param(&params, "target_id")?,
    })
}

#[derive(Debug, Clone)]
pub(crate) struct DiscoveredTarget {
    pub(crate) target: String,
    pub(crate) labels: HashMap<String, String>,
    host: DiscoveryHost,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ServiceDiscoveryTargetGroup {
    pub targets: Vec<String>,
    pub labels: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ServiceDiscoveryHostPreview {
    /// The candidate's own inventory id: a `service` row keeps the service id
    /// and an `ip_address` row keeps the IP record's UUID, never a parent's id.
    pub host_id: Uuid,
    /// The row's own display name. An `ip_address` row carries its own
    /// `dns_name`, empty when the record declares none.
    pub host_name: String,
    /// The address this row publishes. An `ip_address` row carries the selected
    /// record's address without its CIDR suffix.
    pub host_address: String,
    /// Candidate kind: `device`, `virtual_machine`, `service` or `ip_address`.
    pub kind: String,
    pub site_name: Option<String>,
    pub tenant_name: Option<String>,
    pub role_name: Option<String>,
    pub status: Option<String>,
    pub scrapes: Vec<MonitoringScrapeConfig>,
    pub metrics: Vec<MonitoringMetricDescriptor>,
    pub inspector_metrics: Vec<MonitoringMetricDescriptor>,
    pub metric_sources: Vec<LatestMetricSourceInfo>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ServiceDiscoveryPreviewResponse {
    pub groups: Vec<ServiceDiscoveryTargetGroup>,
    pub hosts: Vec<ServiceDiscoveryHostPreview>,
    pub groups_count: usize,
    pub targets_count: usize,
    /// Exact count of visible hosts that survive the status allow-lists and the
    /// eligibility filter (a scrape or a metric), before pagination.
    pub total: usize,
    /// Effective page limit after clamping to the configured maximum.
    pub limit: u32,
    /// Effective page offset, applied after eligibility filtering and never in
    /// SQL, so a dropped row cannot shift the page.
    pub offset: u32,
    /// Candidate hosts this request was allowed to scan. Exceeding the budget
    /// fails the whole request rather than publishing a partial total.
    pub scan_limit: u32,
    /// True only when this page is the whole visible eligible set: the first
    /// page of a fleet that fits inside the effective limit.
    pub complete: bool,
    /// Stable reason counts over every visible candidate host, exclusions
    /// included, using the canonical coverage vocabulary.
    pub reason_totals: CoverageReasonTotalsResponse,
    /// Every visible host matching the request scope, including hosts the
    /// status allow-lists keep out of the rendered page.
    pub matched_hosts: usize,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ConnectionTargetObservabilityResponse {
    pub target: ServiceDiscoveryHostPreview,
    pub groups: Vec<ServiceDiscoveryTargetGroup>,
    pub targets_count: usize,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct LatestMetricsResponse {
    pub configured: bool,
    pub items: Vec<LatestMetricItem>,
    pub message: Option<String>,
    pub source: Option<LatestMetricSourceInfo>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct LatestMetricItem {
    pub metric_query_id: Option<Uuid>,
    pub query: String,
    pub query_type: Option<String>,
    pub executed_query: Option<String>,
    pub name: Option<String>,
    pub label: Option<String>,
    pub unit: Option<String>,
    pub value_type: Option<String>,
    pub widget_type: Option<String>,
    pub source_type: Option<String>,
    pub status: String,
    pub value: Option<Value>,
    /// Source-native observation time, or null when unavailable.
    #[schema(required = true, nullable = true)]
    pub observed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Source-owned expiry time, or null when no policy is available.
    #[schema(required = true, nullable = true)]
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct HostLabelsResponse {
    pub hosts: Vec<HostLabelEntry>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct HostLabelEntry {
    pub host_id: Uuid,
    pub metrics: Vec<HostLabelMetric>,
    /// Active alerts correlated to this host, served from the cached alert
    /// state. Empty when no alert entry exists for the host; alert presence is
    /// independent of the metrics `stale` flag.
    pub alerts: Vec<HostAlert>,
    #[schema(required = true, nullable = true)]
    pub alerts_updated_at: Option<String>,
    pub alerts_stale: bool,
    pub updated_at: Option<String>,
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct HostLabelMetric {
    /// Persistent metric identity copied from the cached descriptor, so a
    /// cached label can request its exact history instead of the query text.
    pub metric_query_id: Option<Uuid>,
    pub source_type: Option<String>,
    pub query_type: Option<String>,
    pub query: String,
    // dynamic: raw promql passthrough — the cached Prometheus series value is
    // rendered unchanged by the frontend `metricDisplay`/`MetricWidgetCard`.
    pub value: Value,
    /// Display fields copied from the host-specific descriptor, so the value
    /// renders self-contained. Names and types mirror
    /// `MonitoringMetricDescriptor`.
    pub label: Option<String>,
    pub unit: Option<String>,
    pub value_type: Option<String>,
    pub widget_type: Option<String>,
    pub list_render: String,
    pub options: Value,
    /// Visual grouping copied from the descriptor.
    pub category: Option<String>,
    /// Optional backend semantic. `availability` marks the canonical host up/down metric.
    pub semantic: Option<String>,
    /// Source-native observation time of the cached sample, when the provider
    /// supplies one. `null` for Prometheus-compatible sources, which have no
    /// native clock; never synthesized from the cache-write time.
    #[schema(nullable = true)]
    pub observed_at: Option<String>,
    /// Source-owned expiry of the cached sample; `null` when the source has no
    /// native clock.
    #[schema(nullable = true)]
    pub expires_at: Option<String>,
}

#[derive(Debug)]
pub(crate) struct DiscoveryRequestOptions {
    pub(crate) kind_label: Option<&'static str>,
    pub(crate) target_source: TargetSource,
    pub(crate) grouping: GroupingMode,
    pub(crate) group_fields: Vec<GroupByField>,
    pub(crate) default_port: Option<u16>,
    pub(crate) default_scheme: String,
    pub(crate) default_metrics_path: String,
    pub(crate) default_job: Option<String>,
    pub(crate) device_job: Option<String>,
    pub(crate) vm_job: Option<String>,
    pub(crate) dedup_targets: bool,
    pub(crate) page: DiscoveryPage,
    pub(crate) filters: DiscoveryHostFilters,
    pub(crate) extra_labels: HashMap<String, String>,
    pub(crate) with_port: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DiscoveryPage {
    pub(crate) limit: u32,
    pub(crate) offset: u32,
}

#[derive(Debug)]
pub(crate) struct DiscoveryRender {
    pub(crate) groups: Vec<ServiceDiscoveryTargetGroup>,
    pub(crate) targets_count: usize,
}

/// Human preview page: the rendered targets plus the completeness metadata
/// that makes its `total` honest.
#[derive(Debug)]
struct ServiceDiscoveryPage {
    groups: Vec<ServiceDiscoveryTargetGroup>,
    hosts: Vec<DiscoveryHost>,
    targets_count: usize,
    total: usize,
    scan_limit: u32,
    matched_hosts: usize,
    reason_totals: CoverageReasonTotals,
}

#[derive(Debug)]
pub(crate) struct LatestMetricQueries {
    pub(crate) descriptors: Vec<MonitoringMetricDescriptor>,
    pub(crate) message: Option<String>,
}

impl DiscoveryRequestOptions {
    pub(crate) fn from_query(
        query: &ServiceDiscoveryQuery,
        state: &AppState,
    ) -> Result<Self, AppError> {
        let kind_label = parse_kind_filter(query.kind.as_deref())?;
        let target_source = parse_target_source(query.target.as_deref())?;
        let grouping = parse_grouping_mode(query.group_by.as_deref())?;
        let group_fields = parse_group_fields(query.group_by.as_deref())?;
        let extra_labels = parse_extra_labels(&query.label)?;

        let max_limit = state.settings.monitoring.sd_max_limit.max(1);
        let page = DiscoveryPage {
            limit: query.limit.unwrap_or(max_limit).clamp(1, max_limit),
            offset: query.offset.unwrap_or(0),
        };

        let with_port = query.with_port.unwrap_or(true);
        let default_port = if with_port {
            let selected_port = query
                .port
                .unwrap_or(state.settings.monitoring.sd_default_port);
            if selected_port == 0 {
                return Err(AppError::Validation(
                    "Query parameter `port` must be greater than 0".to_string(),
                ));
            }
            Some(selected_port)
        } else {
            None
        };

        let default_scheme = first_non_empty(
            query.scheme.as_deref(),
            Some(state.settings.monitoring.sd_default_scheme.as_str()),
        )
        .unwrap_or("http")
        .to_ascii_lowercase();

        let default_metrics_path = normalize_metrics_path(
            first_non_empty(
                query.metrics_path.as_deref(),
                Some(state.settings.monitoring.sd_default_metrics_path.as_str()),
            )
            .unwrap_or("/metrics"),
        );

        let default_job = first_non_empty(
            query.job.as_deref(),
            Some(state.settings.monitoring.sd_default_job.as_str()),
        )
        .map(str::to_string);

        let filters = DiscoveryHostFilters {
            host_id: None,
            host_ids: None,
            // This resolver is the one place that turns a request into the
            // candidate kind set. The default view is every targetable object,
            // services included, because every surface built on it renders
            // service targets; an explicit `kind` narrows it to exactly one.
            // Host-bound consumers never come through here: they build
            // `DiscoveryHostFilters::host_only()` themselves.
            kinds: Some(
                kind_label.map_or_else(DiscoveryHostFilters::all_kinds, |kind| {
                    vec![kind.to_string()]
                }),
            ),
            site_id: query.site_id,
            tenant_id: query.tenant_id,
            role_id: query.role_id,
            status: normalize_string(query.status.as_deref()),
            site_status: normalize_string(query.site_status.as_deref()),
            allowed_statuses: None,
            allowed_site_statuses: None,
            search: normalize_string(query.search.as_deref()),
            fetch_limit: max_limit,
            fetch_offset: page.offset,
        };

        Ok(Self {
            kind_label,
            target_source,
            grouping,
            group_fields,
            default_port,
            default_scheme,
            default_metrics_path,
            default_job,
            device_job: first_non_empty(query.device_job.as_deref(), None).map(str::to_string),
            vm_job: first_non_empty(query.vm_job.as_deref(), None).map(str::to_string),
            dedup_targets: query.dedup.unwrap_or(true),
            page,
            filters,
            extra_labels,
            with_port,
        })
    }

    fn metric_kind_label(&self) -> &str {
        self.kind_label.unwrap_or("all")
    }
}

fn service_discovery_error_response(error: AppError) -> Response {
    metrics::record_service_discovery_error();
    handle_app_error(error)
}

fn reject_machine_pagination(query: &ServiceDiscoveryQuery) -> Result<(), AppError> {
    if query.limit.is_some() || query.offset.is_some() {
        return Err(AppError::Validation(
            "Machine service discovery does not support limit or offset".to_string(),
        ));
    }
    Ok(())
}

pub async fn metrics_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<MonitoringAuthQuery>,
) -> impl IntoResponse {
    if !is_monitoring_request_authorized(
        &headers,
        query.token.as_deref(),
        state.settings.monitoring.metrics_token.as_deref(),
    ) {
        return handle_app_error(AppError::Auth("Invalid monitoring token".to_string()));
    }

    match metrics::render_prometheus_text() {
        Ok(payload) => (
            StatusCode::OK,
            [(
                CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8".to_string(),
            )],
            payload,
        )
            .into_response(),
        Err(error) => handle_app_error(error),
    }
}

pub async fn service_discovery_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> impl IntoResponse {
    let cache_key = discovery_cache_key(raw_query.as_deref());
    let query = match parse_service_discovery_query(raw_query) {
        Ok(value) => value,
        Err(error) => return service_discovery_error_response(error),
    };

    if !is_service_discovery_request_authorized(
        &headers,
        query.token.as_deref(),
        state.settings.monitoring.sd_token.as_deref(),
        state.settings.monitoring.sd_public_enabled,
    ) {
        metrics::record_service_discovery_error();
        return handle_app_error(AppError::Auth(
            "Invalid service discovery token".to_string(),
        ));
    }

    if let Err(error) = reject_machine_pagination(&query) {
        return service_discovery_error_response(error);
    }

    let options = match DiscoveryRequestOptions::from_query(&query, &state) {
        Ok(value) => value,
        Err(error) => return service_discovery_error_response(error),
    };

    // No row visibility: this is the machine-identity feed (vmagent HTTP SD
    // authenticated by `sd_token`), a trusted-infrastructure consumer that must
    // see the whole fleet. The render is shared per query so vmagent's poll
    // interval does not spend one database transaction per scrape.
    let outcome = state
        .discovery_snapshot_cache
        .get_or_render(&cache_key, || async {
            DiscoverySnapshot::from_render(render_machine_snapshot(&state, &options).await?)
        })
        .await;
    match outcome {
        Ok(snapshot) => {
            metrics::record_service_discovery_success(
                options.metric_kind_label(),
                snapshot.targets_count,
            );

            (StatusCode::OK, Json(&snapshot.groups)).into_response()
        }
        Err(error) => {
            metrics::record_service_discovery_error();
            error.response()
        }
    }
}

/// Preview the monitoring scrape targets discovered from inventory assignments.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/sd/preview",
    tag = "monitoring",
    params(ServiceDiscoveryQuery),
    responses(
        (status = 200, description = "Rendered Prometheus HTTP service discovery preview", body = ServiceDiscoveryPreviewResponse),
        (status = "4XX", description = "Service discovery preview request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Service discovery preview request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn service_discovery_preview_handler(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> impl IntoResponse {
    let query = match parse_service_discovery_query(raw_query) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }

    let options = match DiscoveryRequestOptions::from_query(&query, &state) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    // Row-level visibility: the coarse `Read × Monitoring` gate above admits
    // the preview endpoint as a whole; WHICH candidates appear is decided per
    // kind by `resolve_discovery_visibility` — devices and virtual machines by
    // their typed Inventory projection with the connection-target leg, services
    // and addresses by their own object leg plus their parent's. No applicable
    // grant → empty preview.
    let visibility = match resolve_discovery_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    match render_service_discovery(&state, &options, Some(&visibility), true).await {
        Ok(render) => {
            let ServiceDiscoveryPage {
                groups,
                hosts,
                targets_count,
                total,
                scan_limit,
                matched_hosts,
                reason_totals,
            } = render;
            let response = ServiceDiscoveryPreviewResponse {
                groups_count: groups.len(),
                targets_count,
                groups,
                hosts: hosts
                    .iter()
                    .map(|host| target_preview_from_host(&state, host))
                    .collect(),
                total,
                limit: options.page.limit,
                offset: options.page.offset,
                scan_limit,
                complete: options.page.offset == 0 && total <= options.page.limit as usize,
                reason_totals: super::coverage::reason_totals_response(reason_totals),
                matched_hosts,
            };
            (StatusCode::OK, Json(response)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Get observability data for a connection target.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/targets/{id}",
    tag = "monitoring",
    params(
        ServiceDiscoveryQuery,
        ("id" = Uuid, Path, description = "Connection target id")
    ),
    responses(
        (status = 200, description = "Connection target observability discovery and metric descriptors", body = ConnectionTargetObservabilityResponse),
        (status = 404, description = "Connection target not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Connection target observability request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Connection target observability request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn connection_target_observability_handler(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(target_uuid): Path<Uuid>,
    RawQuery(raw_query): RawQuery,
) -> impl IntoResponse {
    let query = match parse_service_discovery_query(raw_query) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_read(&state, &request_context, target_uuid).await {
        return handle_app_error(error);
    }

    let mut options = match DiscoveryRequestOptions::from_query(&query, &state) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    options.filters.host_id = Some(target_uuid);
    options.page = DiscoveryPage {
        limit: 1,
        offset: 0,
    };
    options.filters.fetch_offset = 0;

    // No row visibility: `ensure_monitoring_read` above already enforced the
    // caller's `Read × CONNECTION_TARGET` policies for THIS target id with its
    // resolved attributes — the row filter would re-derive the same decision.
    // Connection-target observability is about ONE inventory host: static
    // external groups do not belong to it.
    match render_service_discovery(&state, &options, None, false).await {
        Ok(render) => {
            let Some(host) = render.hosts.first() else {
                return handle_app_error(AppError::NotFound(
                    "Connection target not found".to_string(),
                ));
            };
            let response = ConnectionTargetObservabilityResponse {
                target: target_preview_from_host(&state, host),
                groups: render.groups,
                targets_count: render.targets_count,
            };
            (StatusCode::OK, Json(response)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Get the latest collected metrics.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/latest",
    tag = "monitoring",
    params(LatestMetricsQuery),
    responses(
        (status = 200, description = "Latest selected metrics from the configured Prometheus-compatible query endpoint", body = LatestMetricsResponse),
        (status = "4XX", description = "Latest metrics request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Latest metrics request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn latest_metrics_handler(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> impl IntoResponse {
    let query = match parse_latest_metrics_query(raw_query) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let request_context = build_request_context(&request_id, auth_context, &headers);
    let access_result = if let Some(target_uuid) = query.target_id {
        ensure_monitoring_read(&state, &request_context, target_uuid).await
    } else {
        ensure_monitoring_config_read(&state, &request_context).await
    };
    if let Err(error) = access_result {
        return handle_app_error(error);
    }

    match latest_metrics_response(&state, &query).await {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Read cached observability list labels for the requested hosts.
///
/// Serves only from the Redis cache populated by the background list-labels
/// poller — never performs external metric queries. Cache misses return a
/// `stale = true` entry rather than an error.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/host-labels",
    tag = "monitoring",
    params(HostLabelsQuery),
    responses(
        (status = 200, description = "Cached per-host observability list labels", body = HostLabelsResponse),
        (status = "4XX", description = "Host labels request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Host labels request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn host_labels_handler(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> impl IntoResponse {
    let host_ids = match parse_host_labels_query(raw_query) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let generation = match alert_cache_generation(&state.db_pool).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }

    // Row-level visibility: `host_id` is caller-supplied and the
    // coarse `Read × Monitoring` gate above does not scope WHICH hosts may be
    // probed — without this filter a constrained caller could read cached
    // metrics/alerts for an arbitrary host UUID. Hidden ids come back as the
    // same `stale = true` placeholder a cache miss produces, so the response
    // shape is unchanged and row existence is not disclosed.
    let visible_ids = match resolve_connection_target_visibility(&state, &request_context).await {
        Ok(ConnectionTargetVisibility::All) => host_ids.clone(),
        Ok(ConnectionTargetVisibility::None) => Vec::new(),
        Ok(ConnectionTargetVisibility::Restricted(predicate)) => {
            match state
                .repositories
                .discovery
                .list_visible_host_ids(&host_ids, &predicate)
                .await
            {
                Ok(ids) => ids,
                Err(error) => return handle_app_error(error),
            }
        }
        Err(error) => return handle_app_error(error),
    };

    match fetch_host_labels(&state, &host_ids, &visible_ids, generation).await {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

pub(crate) fn parse_host_labels_query(raw_query: Option<String>) -> Result<Vec<Uuid>, AppError> {
    let params = parse_repeated_query_params(raw_query);
    query_values(&params, "host_id")
        .into_iter()
        .filter(|value| !value.trim().is_empty())
        .map(|value| {
            Uuid::parse_str(value.trim()).map_err(|_| {
                AppError::Validation("Query parameter `host_id` has an invalid value".to_string())
            })
        })
        .collect()
}

/// Apply the SD label settings' status allow-lists exactly as `/sd` and
/// `/sd/preview` do: an explicit request status wins, otherwise the settings
/// decide which hosts are active.
pub(crate) fn apply_sd_filter_defaults(
    filters: &mut DiscoveryHostFilters,
    label_settings: &MonitoringSdLabelGroups,
) {
    apply_sd_device_status_filter(filters, label_settings);
    apply_sd_site_status_filter(filters, label_settings);
}

pub(crate) fn apply_sd_device_status_filter(
    filters: &mut DiscoveryHostFilters,
    label_settings: &MonitoringSdLabelGroups,
) {
    if filters.status.is_none() {
        filters.allowed_statuses = Some(label_settings.device_statuses.clone());
    }
}

pub(crate) fn apply_sd_site_status_filter(
    filters: &mut DiscoveryHostFilters,
    label_settings: &MonitoringSdLabelGroups,
) {
    if filters.site_status.is_none() {
        filters.allowed_site_statuses = Some(label_settings.site_statuses.clone());
    }
}

async fn enrich_groups_with_allowlisted_custom_fields(
    pool: &sqlx::PgPool,
    allowlisted_ids: &[Uuid],
    hosts: &[DiscoveryHost],
    groups: &mut [ServiceDiscoveryTargetGroup],
) -> Result<(), AppError> {
    use crate::contexts::config::domain::{
        SdCustomFieldDescriptor, project_sd_custom_field_labels,
    };

    let def_rows: Vec<(Uuid, String, String, bool)> = sqlx::query_as(
        "SELECT id, name, field_type, is_secret FROM custom_field_definition WHERE id = ANY($1) AND is_secret = false ORDER BY name ASC",
    )
    .bind(allowlisted_ids)
    .fetch_all(pool)
    .await
    .map_err(|error| AppError::Database(format!("Failed to load SD custom field definitions: {error}")))?;

    let descriptors: Vec<SdCustomFieldDescriptor> = def_rows
        .into_iter()
        .map(|(id, name, field_type, is_secret)| SdCustomFieldDescriptor {
            id,
            name,
            field_type,
            is_secret,
        })
        .collect();
    if descriptors.is_empty() {
        return Ok(());
    }

    let mut device_ids = Vec::new();
    let mut vm_ids = Vec::new();
    for host in hosts {
        match host.kind.as_str() {
            "device" => device_ids.push(host.host_id),
            "virtual_machine" => vm_ids.push(host.host_id),
            _ => {}
        }
    }
    device_ids.sort();
    device_ids.dedup();
    vm_ids.sort();
    vm_ids.dedup();

    let mut cf_by_host: HashMap<Uuid, serde_json::Map<String, serde_json::Value>> = HashMap::new();
    if !device_ids.is_empty() {
        let rows: Vec<(Uuid, Option<serde_json::Value>)> = sqlx::query_as(
            "SELECT id, custom_field_data FROM dcim_device WHERE id = ANY($1)",
        )
        .bind(&device_ids)
        .fetch_all(pool)
        .await
        .map_err(|error| AppError::Database(format!("Failed to load device custom_field_data for SD: {error}")))?;
        for (id, value) in rows {
            if let Some(serde_json::Value::Object(map)) = value {
                cf_by_host.insert(id, map);
            }
        }
    }
    if !vm_ids.is_empty() {
        let rows: Vec<(Uuid, Option<serde_json::Value>)> = sqlx::query_as(
            "SELECT id, custom_field_data FROM virtualization_virtualmachine WHERE id = ANY($1)",
        )
        .bind(&vm_ids)
        .fetch_all(pool)
        .await
        .map_err(|error| AppError::Database(format!("Failed to load VM custom_field_data for SD: {error}")))?;
        for (id, value) in rows {
            if let Some(serde_json::Value::Object(map)) = value {
                cf_by_host.insert(id, map);
            }
        }
    }

    for group in groups {
        let Some(target_id_str) = group.labels.get("piping_target_id") else {
            continue;
        };
        let Ok(target_id) = Uuid::parse_str(target_id_str) else {
            continue;
        };
        let Some(raw_map) = cf_by_host.get(&target_id) else {
            continue;
        };
        let extra = project_sd_custom_field_labels(&descriptors, raw_map, &group.labels);
        group.labels.extend(extra);
    }

    Ok(())
}

async fn render_service_discovery(
    state: &AppState,
    options: &DiscoveryRequestOptions,
    visibility: Option<&DiscoveryVisibility>,
    include_static_groups: bool,
) -> Result<ServiceDiscoveryPage, AppError> {
    // One bounded resolution produces the visible candidates, the canonical
    // coverage reasons and the enriched hosts. The page below is a selection
    // from that already-resolved fleet, so an ineligible row can never consume
    // an SQL page slot.
    let resolution =
        super::coverage::resolve_monitoring_candidates(state, options, None, visibility).await?;
    let MonitoringCandidateResolution {
        label_settings,
        active_hosts,
        coverage,
        scan_limit,
        target_budget,
        ..
    } = resolution;

    let eligible_hosts = apply_post_filters(active_hosts);
    ensure_grouping_preserves_address_identity(options.grouping, &eligible_hosts)?;
    let total = eligible_hosts.len();
    let paged_hosts = eligible_hosts
        .into_iter()
        .skip(options.page.offset as usize)
        .take(options.page.limit as usize)
        .collect::<Vec<_>>();

    let discovered_targets = discover_targets_bounded(&paged_hosts, options, target_budget)?;
    let mut groups = build_target_groups(
        discovered_targets,
        options.grouping,
        &options.group_fields,
        options.dedup_targets,
        &label_settings,
    );

    if matches!(options.grouping, GroupingMode::PerTarget)
        && !label_settings.custom_field_ids.is_empty()
        && !groups.is_empty()
    {
        enrich_groups_with_allowlisted_custom_fields(
            &state.db_pool,
            &label_settings.custom_field_ids,
            &paged_hosts,
            &mut groups,
        )
        .await?;
    }

    // External endpoints are a separate target source: they never pass through
    // the inventory host pipeline, so host count cannot multiply them.
    if include_static_groups {
        let static_groups =
            repository::list_static_target_groups_for_render(&state.db_pool).await?;
        groups.extend(render_static_target_groups(
            &static_groups,
            options.dedup_targets,
        ));
    }

    let targets_count: usize = groups.iter().map(|group| group.targets.len()).sum();

    Ok(ServiceDiscoveryPage {
        groups,
        hosts: paged_hosts,
        targets_count,
        total,
        scan_limit,
        matched_hosts: coverage.totals.hosts_total,
        reason_totals: coverage.reason_totals(),
    })
}

fn discover_targets_bounded(
    hosts: &[DiscoveryHost],
    options: &DiscoveryRequestOptions,
    limit: usize,
) -> Result<Vec<DiscoveredTarget>, AppError> {
    let mut targets = Vec::new();
    for host in hosts {
        for scrape in &host.monitoring.scrapes {
            let remaining = limit.saturating_sub(targets.len());
            let discovered = build_discovered_targets_for_scrape_bounded(
                host,
                scrape,
                options,
                remaining.saturating_add(1),
            );
            if discovered.len() > remaining {
                return Err(AppError::Validation(
                    "Service discovery target budget exceeded".to_string(),
                ));
            }
            targets.extend(discovered);
        }
    }
    Ok(targets)
}

pub(super) const SD_BATCH_SIZE: u32 = 256;
const SD_MAX_SCAN: u32 = 100_000;

/// Candidate-scan ceiling for the human discovery and coverage views.
///
/// `sd_max_limit` bounds one rendered page, so ten pages' worth of candidates is
/// enough to resolve the whole visible fleet for a response while keeping the
/// scan bounded. The coverage view and the preview must publish the same exact
/// totals, so both resolve candidates under this one limit.
pub(crate) fn sd_scan_limit(state: &AppState) -> u32 {
    state
        .settings
        .monitoring
        .sd_max_limit
        .max(1)
        .saturating_mul(10)
        .min(SD_MAX_SCAN)
}

/// Materialized-target ceiling for one human discovery or coverage response.
pub(crate) fn sd_target_budget(state: &AppState) -> usize {
    state.settings.monitoring.sd_max_limit.clamp(1, SD_MAX_SCAN) as usize
}

async fn render_machine_snapshot(
    state: &AppState,
    options: &DiscoveryRequestOptions,
) -> Result<DiscoveryRender, AppError> {
    use crate::contexts::config::infrastructure::persistence::SqlxMonitoringSdLabelSettingsRepository;
    use piping_inventory_domain::inventory::infrastructure::persistence::SqlxDiscoveryRepository;

    let target_budget = state.settings.monitoring.sd_max_limit.clamp(1, SD_MAX_SCAN) as usize;
    let scan_budget = state
        .settings
        .monitoring
        .sd_max_limit
        .max(1)
        .saturating_mul(10)
        .min(SD_MAX_SCAN);
    let mut tx = state
        .db_pool
        .begin()
        .await
        .map_err(AppError::DatabaseSource)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(AppError::DatabaseSource)?;
    let label_settings = SqlxMonitoringSdLabelSettingsRepository::get_on(&mut *tx).await?;
    let mut filters = options.filters.clone();
    apply_sd_filter_defaults(&mut filters, &label_settings);
    let mut offset = 0;
    let mut targets = Vec::new();
    loop {
        filters.fetch_offset = offset;
        filters.fetch_limit = SD_BATCH_SIZE.min(scan_budget - offset + 1);
        let rows =
            SqlxDiscoveryRepository::list_discovery_hosts_on(&mut tx, &filters, None).await?;
        if rows.len() > (scan_budget - offset) as usize {
            return Err(AppError::Validation(
                "Service discovery scan budget exceeded".to_string(),
            ));
        }
        let count = rows.len() as u32;
        let hosts = enrich_hosts_with_monitoring_on(
            &mut tx,
            &state.settings.monitoring,
            discovery_hosts_from_rows(rows),
        )
        .await?;
        let eligible = apply_post_filters(hosts);
        ensure_grouping_preserves_address_identity(options.grouping, &eligible)?;
        for host in eligible {
            for scrape in &host.monitoring.scrapes {
                let discovered = build_discovered_targets_for_scrape_bounded(
                    &host,
                    scrape,
                    options,
                    target_budget.saturating_sub(targets.len()) + 1,
                );
                if discovered.len() > target_budget.saturating_sub(targets.len()) {
                    return Err(AppError::Validation(
                        "Service discovery target budget exceeded".to_string(),
                    ));
                }
                targets.extend(discovered);
            }
        }
        offset += count;
        if count < filters.fetch_limit {
            break;
        }
    }
    tx.commit().await.map_err(AppError::DatabaseSource)?;
    let mut groups = build_target_groups(
        targets,
        options.grouping,
        &options.group_fields,
        options.dedup_targets,
        &label_settings,
    );
    // External endpoints are a separate target source: they never pass through
    // the inventory host pipeline, so host count cannot multiply them.
    let static_groups = repository::list_static_target_groups_for_render(&state.db_pool).await?;
    groups.extend(render_static_target_groups(
        &static_groups,
        options.dedup_targets,
    ));
    for group in &mut groups {
        group.targets.sort();
    }
    groups.sort_by_key(|group| stable_label_key(&group.labels));
    let targets_count = groups.iter().map(|group| group.targets.len()).sum();
    Ok(DiscoveryRender {
        groups,
        targets_count,
    })
}

fn target_preview_from_host(state: &AppState, host: &DiscoveryHost) -> ServiceDiscoveryHostPreview {
    ServiceDiscoveryHostPreview {
        host_id: host.host_id,
        host_name: host.host_name.clone(),
        host_address: host.host_address.clone(),
        kind: host.kind.clone(),
        site_name: host.site_name.clone(),
        tenant_name: host.tenant_name.clone(),
        role_name: host.role_name.clone(),
        status: host.status.clone(),
        scrapes: host.monitoring.scrapes.clone(),
        metrics: host.monitoring.metrics.clone(),
        inspector_metrics: host.monitoring.inspector_metrics.clone(),
        metric_sources: metric_source_infos_for_host(state, host),
    }
}

/// Distinct source types the canonical resolver resolves for this host.
///
/// The list-row contract needs to know WHICH descriptor families can return
/// values, never what endpoint or credential answers them, so only the type
/// leaves the server. Derived from [`metric_source_infos_for_host`] so the
/// resolution rules — including the settings fallback — stay in one owner.
pub(super) fn resolved_metric_source_types(state: &AppState, host: &DiscoveryHost) -> Vec<String> {
    let mut types = Vec::new();
    for info in metric_source_infos_for_host(state, host) {
        let Some(source_type) = info.source_type else {
            continue;
        };
        if !types.iter().any(|existing| existing == &source_type) {
            types.push(source_type);
        }
    }
    types
}

pub(super) fn metric_source_infos_for_host(
    state: &AppState,
    host: &DiscoveryHost,
) -> Vec<LatestMetricSourceInfo> {
    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    for descriptor in &host.monitoring.metrics {
        let source_type = descriptor_source_type(descriptor).to_ascii_lowercase();
        if !seen.insert(source_type.clone()) {
            continue;
        }
        if let Some(info) =
            resolve_metric_query_source_info(state, &host.monitoring.query_sources, &source_type)
        {
            sources.push(info);
        }
    }
    sources
}

fn resolve_metric_query_source_info(
    state: &AppState,
    sources: &[MonitoringQuerySourceConfig],
    requested_source_type: &str,
) -> Option<LatestMetricSourceInfo> {
    let selected_source = sources
        .iter()
        .find(|source| source_type_matches_descriptor(&source.source_type, requested_source_type));

    let query_url = selected_source
        .and_then(|source| source.query_url.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            prometheus_compatible_settings_query_url(
                &state.settings.monitoring,
                requested_source_type,
            )
        })?;

    let configured_from = if selected_source
        .and_then(|source| source.query_url.as_deref())
        .map(str::trim)
        .is_some_and(|value| !value.is_empty())
    {
        "monitoring_domain".to_string()
    } else {
        "global_settings".to_string()
    };

    let source_type = selected_source
        .map(|source| source.source_type.clone())
        .unwrap_or_else(|| {
            if is_prometheus_compatible_source_type(requested_source_type) {
                "prometheus".to_string()
            } else {
                requested_source_type.to_ascii_lowercase()
            }
        });

    Some(LatestMetricSourceInfo {
        name: selected_source.and_then(|source| source.name.clone()),
        source_type: Some(source_type),
        configured_from,
        query_url: redacted_url(&query_url),
        credential_ref: selected_source
            .and_then(|source| source.credential_secret_id)
            .map(|secret_id| secret_id.to_string()),
    })
}

async fn select_latest_metric_inputs(
    state: &AppState,
    query: &LatestMetricsQuery,
) -> Result<
    (
        LatestMetricQueries,
        Vec<MonitoringQuerySourceConfig>,
        Option<DiscoveryHost>,
    ),
    AppError,
> {
    let max_queries = state.settings.monitoring.query_max_queries.max(1) as usize;
    if let Some(target_id) = query.target_id {
        let host = fetch_host_monitoring_config(state, target_id).await?;
        let selected_queries = select_latest_metric_descriptors(
            MetricDescriptorSelection {
                queries: &query.query,
                metric_query_ids: &query.metric_query_id,
                require_selected_query_text: false,
            },
            &host.monitoring.metrics,
            max_queries,
            "Connection target has no configured metric descriptors",
            "Connection-target metric queries must match configured connection target metric descriptors",
        )?;
        Ok((
            selected_queries,
            host.monitoring.query_sources.clone(),
            Some(host),
        ))
    } else {
        let descriptors = fetch_global_monitoring_descriptors(state).await?;
        let selected_queries = select_latest_metric_descriptors(
            MetricDescriptorSelection {
                queries: &query.query,
                metric_query_ids: &query.metric_query_id,
                require_selected_query_text: false,
            },
            &descriptors,
            max_queries,
            "No configured metric descriptors are available",
            "Global metric queries must match configured metric descriptors",
        )?;
        Ok((
            selected_queries,
            monitoring_persistence::fetch_global_query_sources(&state.db_pool).await?,
            None,
        ))
    }
}

async fn execute_latest_metric(
    source: &ResolvedMetricQuerySource,
    descriptor: &MonitoringMetricDescriptor,
    host: Option<&DiscoveryHost>,
) -> Result<(Value, String), String> {
    let client = metric_query_http_client(source.pinned_resolution.as_ref())?;
    if is_zabbix_source_type(&source.source_type) {
        return match host {
            Some(host) => fetch_latest_zabbix_metric(&client, source, descriptor, host).await,
            None => Err("Zabbix latest metrics require a target_id".to_string()),
        };
    }
    let executed_query = host
        .map(|host| render_host_metric_query(&descriptor.query, host))
        .unwrap_or_else(|| descriptor.query.clone());
    fetch_latest_prometheus_metric_for_host(
        &client,
        source,
        &executed_query,
        &descriptor.query,
        host,
    )
    .await
    .map(|value| (value, executed_query))
}

async fn latest_metrics_response(
    state: &AppState,
    query: &LatestMetricsQuery,
) -> Result<LatestMetricsResponse, AppError> {
    let (selected_queries, query_sources, host) = select_latest_metric_inputs(state, query).await?;

    for descriptor in &selected_queries.descriptors {
        if descriptor.query.len() > 512 {
            return Err(AppError::Validation(
                "Metric query length must not exceed 512 characters".to_string(),
            ));
        }
    }

    if selected_queries.descriptors.is_empty() {
        return Ok(LatestMetricsResponse {
            configured: true,
            items: Vec::new(),
            message: selected_queries.message,
            source: None,
        });
    }

    let mut resolved_sources = HashMap::<String, Option<ResolvedMetricQuerySource>>::new();
    let mut first_source_info = None;
    let mut any_source_configured = false;
    let mut items = Vec::with_capacity(selected_queries.descriptors.len());

    for descriptor in selected_queries.descriptors {
        let source_type = descriptor_source_type(&descriptor).to_string();
        let source = if let Some(source) = resolved_sources.get(&source_type) {
            source.clone()
        } else {
            let source = resolve_metric_query_source(
                &state.settings.monitoring,
                state.services.secret_store.as_ref(),
                &query_sources,
                &source_type,
            )
            .await?;
            resolved_sources.insert(source_type.clone(), source.clone());
            source
        };

        let Some(source) = source else {
            items.push(latest_metric_error_item(
                &descriptor,
                None,
                "Monitoring metric source is not configured for this provider",
            ));
            continue;
        };

        any_source_configured = true;
        if first_source_info.is_none() {
            first_source_info = Some(source.info.clone());
        }

        let value = execute_latest_metric(&source, &descriptor, host.as_ref()).await;

        items.push(match value {
            Ok((value, executed_query)) => latest_metric_success_item(
                &descriptor,
                &source.source_type,
                &source.options,
                Some(executed_query),
                value,
            ),
            Err(error) => latest_metric_error_item(&descriptor, Some(source.source_type), &error),
        });
    }

    if !any_source_configured {
        return Ok(LatestMetricsResponse {
            configured: false,
            items: Vec::new(),
            message: Some(
                "Monitoring metric source is not configured; create a monitoring query source assignment or set monitoring.query_url".to_string(),
            ),
            source: None,
        });
    }

    Ok(LatestMetricsResponse {
        configured: true,
        items,
        message: selected_queries.message,
        source: first_source_info,
    })
}

/// Read cached list labels for a set of hosts directly from Redis (no external
/// calls). Returns one entry per requested host, in request order; cache misses
/// are marked stale. Only ids in `visible_ids` (the caller's row-visibility set)
/// touch the cache — hidden ids yield the same stale placeholder as
/// a miss, so they are indistinguishable from unknown hosts.
async fn fetch_host_labels(
    state: &AppState,
    host_ids: &[Uuid],
    visible_ids: &[Uuid],
    generation: i64,
) -> Result<HostLabelsResponse, AppError> {
    let visible: HashSet<Uuid> = visible_ids.iter().copied().collect();
    // Preserve request order (and duplicates) while dropping hidden ids, so the
    // cache results zip back positionally against the visible subsequence.
    let cached_ids: Vec<Uuid> = host_ids
        .iter()
        .copied()
        .filter(|host_id| visible.contains(host_id))
        .collect();

    // One MGET over the labels + alerts keys for the whole batch (the context
    // reader concatenates both key families), so a 50-id batch is a single
    // round trip instead of two sequential MGETs.
    let cached_states = if cached_ids.is_empty() {
        Vec::new()
    } else {
        let mut redis = state.redis.clone();
        read_host_states(&state.db_pool, &mut redis, &cached_ids, generation).await?
    };

    let mut cached_entries = cached_states.into_iter();
    let hosts = host_ids
        .iter()
        .map(|host_id| {
            let cached = if visible.contains(host_id) {
                cached_entries.next()
            } else {
                None
            };
            let Some(cached_state) = cached else {
                return stale_host_label_entry(*host_id);
            };
            // Alerts are an additive, independent cache: a miss yields an empty
            // list and never marks the metrics entry stale.
            let (alerts, alerts_updated_at, alerts_stale) = match cached_state.alerts {
                Some(payload) => (payload.alerts, Some(payload.updated_at), false),
                None => (Vec::new(), None, true),
            };

            match cached_state.labels {
                Some(payload) => HostLabelEntry {
                    host_id: *host_id,
                    metrics: payload
                        .metrics
                        .into_iter()
                        .map(|metric| HostLabelMetric {
                            metric_query_id: metric.metric_query_id,
                            source_type: metric.source_type,
                            query_type: metric.query_type,
                            query: metric.query,
                            value: metric.value,
                            label: metric.label,
                            unit: metric.unit,
                            value_type: metric.value_type,
                            widget_type: metric.widget_type,
                            list_render: metric.list_render,
                            options: metric.options,
                            category: metric.category,
                            semantic: metric.semantic,
                            observed_at: metric.observed_at,
                            expires_at: metric.expires_at,
                        })
                        .collect(),
                    alerts,
                    alerts_updated_at,
                    alerts_stale,
                    updated_at: Some(payload.updated_at),
                    stale: false,
                },
                None => HostLabelEntry {
                    host_id: *host_id,
                    metrics: Vec::new(),
                    alerts,
                    alerts_updated_at,
                    alerts_stale,
                    updated_at: None,
                    stale: true,
                },
            }
        })
        .collect();
    Ok(HostLabelsResponse { hosts })
}

/// The placeholder entry a hidden or uncached host id resolves to — identical
/// in shape to a cache miss, so callers cannot distinguish "hidden by policy"
/// from "not cached yet".
fn stale_host_label_entry(host_id: Uuid) -> HostLabelEntry {
    HostLabelEntry {
        host_id,
        metrics: Vec::new(),
        alerts: Vec::new(),
        alerts_updated_at: None,
        alerts_stale: true,
        updated_at: None,
        stale: true,
    }
}

#[cfg(test)]
mod host_label_availability_tests {
    use super::*;

    #[test]
    fn hidden_or_unknown_placeholder_has_no_alert_freshness() {
        let entry = stale_host_label_entry(Uuid::nil());
        let value = serde_json::to_value(entry).expect("serialize placeholder");
        assert_eq!(value["alerts"], serde_json::json!([]));
        assert_eq!(value["alerts_updated_at"], Value::Null);
        assert_eq!(value["alerts_stale"], true);
        assert_eq!(value["updated_at"], Value::Null);
        assert_eq!(value["stale"], true);
    }
}

#[cfg(test)]
mod machine_pagination_tests {
    use super::*;

    #[test]
    fn rejects_even_zero_offset_and_any_limit() {
        assert!(reject_machine_pagination(&ServiceDiscoveryQuery::default()).is_ok());
        for query in [
            ServiceDiscoveryQuery {
                limit: Some(1),
                ..Default::default()
            },
            ServiceDiscoveryQuery {
                offset: Some(0),
                ..Default::default()
            },
            ServiceDiscoveryQuery {
                offset: Some(1),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                reject_machine_pagination(&query),
                Err(AppError::Validation(_))
            ));
        }
    }

    #[test]
    fn grouping_keys_do_not_merge_distinct_label_values() {
        let left = HashMap::from([("a".to_string(), "x|b=y".to_string())]);
        let right = HashMap::from([
            ("a".to_string(), "x".to_string()),
            ("b".to_string(), "y".to_string()),
        ]);
        assert_ne!(stable_label_key(&left), stable_label_key(&right));
    }
}

#[cfg(test)]
mod latest_metric_observation_tests {
    use super::*;

    fn rfc3339(seconds: i64) -> String {
        chrono::DateTime::from_timestamp(seconds, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    #[test]
    fn zabbix_latest_item_carries_native_observation_and_source_expiry() {
        let clock = chrono::Utc::now().timestamp() - 10;
        let item = latest_metric_success_item(
            &MonitoringMetricDescriptor::default(),
            "zabbix",
            &serde_json::json!({"max_age_seconds": 600}),
            None,
            serde_json::json!({"provider": "zabbix", "clock": clock.to_string(), "value": "42"}),
        );
        let item = serde_json::to_value(item).unwrap();
        assert_eq!(
            item["observed_at"],
            serde_json::json!(rfc3339(clock)),
            "native Zabbix clock must survive serialization as a UTC instant"
        );
        assert_eq!(item["expires_at"], serde_json::json!(rfc3339(clock + 600)));
    }

    #[test]
    fn non_zabbix_and_failed_items_report_unknown_observation_as_null() {
        let prometheus = latest_metric_success_item(
            &MonitoringMetricDescriptor::default(),
            "prometheus",
            &serde_json::json!({}),
            None,
            serde_json::json!({
                "status": "success",
                "data": {"resultType": "vector", "result": [{"metric": {}, "value": [1_700_000_000, "1"]}]}
            }),
        );
        let prometheus = serde_json::to_value(prometheus).unwrap();
        // Prometheus instant vectors carry query evaluation time, not a native
        // measurement, so both fields stay explicit nulls rather than fetch time.
        assert_eq!(prometheus["observed_at"], Value::Null);
        assert_eq!(prometheus["expires_at"], Value::Null);

        let error = latest_metric_error_item(
            &MonitoringMetricDescriptor::default(),
            Some("zabbix".to_string()),
            "boom",
        );
        let error = serde_json::to_value(error).unwrap();
        assert_eq!(error["observed_at"], Value::Null);
        assert_eq!(error["expires_at"], Value::Null);
    }

    #[test]
    fn future_or_expired_native_clock_leaves_observation_unknown() {
        let now = chrono::Utc::now().timestamp();
        // A future clock and a sample outside the default 300-second window.
        for clock in [now + 60, now - 400] {
            let item = latest_metric_success_item(
                &MonitoringMetricDescriptor::default(),
                "zabbix",
                &serde_json::json!({}),
                None,
                serde_json::json!({"provider": "zabbix", "clock": clock.to_string(), "value": "1"}),
            );
            let item = serde_json::to_value(item).unwrap();
            assert_eq!(item["observed_at"], Value::Null, "clock {clock}");
            assert_eq!(item["expires_at"], Value::Null, "clock {clock}");
        }
    }
}

async fn fetch_global_monitoring_descriptors(
    state: &AppState,
) -> Result<Vec<MonitoringMetricDescriptor>, AppError> {
    monitoring_persistence::fetch_enabled_metric_descriptors(&state.db_pool).await
}

/// Native observation and expiry for one latest-metrics item.
///
/// Only the Zabbix provider returns a source-native sample clock in its
/// envelope. Prometheus-compatible instant vectors carry query evaluation
/// times, so their observation stays unknown instead of being mislabeled as a
/// native measurement.
fn latest_metric_native_times(
    source_type: &str,
    options: &Value,
    value: &Value,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)> {
    if !is_zabbix_source_type(source_type) {
        return None;
    }
    let ttl =
        chrono::Duration::try_seconds(i64::try_from(zabbix_max_age_seconds(options).ok()?).ok()?)?;
    zabbix_envelope_sample_times(value, ttl, now)
}

fn latest_metric_success_item(
    descriptor: &MonitoringMetricDescriptor,
    source_type: &str,
    options: &Value,
    executed_query: Option<String>,
    value: Value,
) -> LatestMetricItem {
    let times = latest_metric_native_times(source_type, options, &value, chrono::Utc::now());
    LatestMetricItem {
        metric_query_id: descriptor.metric_query_id,
        query: descriptor.query.clone(),
        query_type: descriptor.query_type.clone(),
        executed_query,
        name: Some(descriptor.name.clone()),
        label: descriptor.label.clone(),
        unit: descriptor.unit.clone(),
        value_type: descriptor.value_type.clone(),
        widget_type: descriptor.widget_type.clone(),
        source_type: Some(source_type.to_string()),
        status: "success".to_string(),
        value: Some(value),
        observed_at: times.map(|(observed_at, _)| observed_at),
        expires_at: times.map(|(_, expires_at)| expires_at),
        error: None,
    }
}

fn latest_metric_error_item(
    descriptor: &MonitoringMetricDescriptor,
    source_type: Option<String>,
    error: &str,
) -> LatestMetricItem {
    LatestMetricItem {
        metric_query_id: descriptor.metric_query_id,
        query: descriptor.query.clone(),
        query_type: descriptor.query_type.clone(),
        executed_query: None,
        name: Some(descriptor.name.clone()),
        label: descriptor.label.clone(),
        unit: descriptor.unit.clone(),
        value_type: descriptor.value_type.clone(),
        widget_type: descriptor.widget_type.clone(),
        source_type,
        status: "error".to_string(),
        value: None,
        observed_at: None,
        expires_at: None,
        error: Some(error.to_string()),
    }
}

fn apply_post_filters(hosts: Vec<DiscoveryHost>) -> Vec<DiscoveryHost> {
    hosts
        .into_iter()
        .filter(|host| !host.monitoring.scrapes.is_empty() || !host.monitoring.metrics.is_empty())
        .collect::<Vec<_>>()
}

pub(crate) fn build_discovered_targets(
    hosts: Vec<DiscoveryHost>,
    options: &DiscoveryRequestOptions,
) -> Vec<DiscoveredTarget> {
    let mut targets = Vec::new();

    for host in hosts {
        for scrape in &host.monitoring.scrapes {
            targets.extend(build_discovered_targets_for_scrape(&host, scrape, options));
        }
    }

    targets
}

pub(crate) fn build_discovered_targets_for_scrape(
    host: &DiscoveryHost,
    scrape: &MonitoringScrapeConfig,
    options: &DiscoveryRequestOptions,
) -> Vec<DiscoveredTarget> {
    build_discovered_targets_for_scrape_bounded(host, scrape, options, usize::MAX)
}

/// Why a `service` candidate renders no target at all.
///
/// A service target is published only on a real address and only at the metrics
/// port its assignment declares (`item_port` else the exporter's declared
/// `default_port`). The request `port`, the configured `sd_default_port`, the
/// `with_port` switch and any listener port belong to the host view and never
/// supply or replace a service's metrics port, so a service that lacks either
/// precondition emits no target. This is the ONE owner of that decision: the
/// render path above skips the scrape, and coverage names the returned block, so
/// the diagnostic cannot disagree with what was rendered.
///
/// `None` means the scrape is renderable, or that the row is a host. A disabled
/// scrape is excluded before this function is consulted.
pub(crate) fn service_target_block(
    host: &DiscoveryHost,
    scrape: &MonitoringScrapeConfig,
) -> Option<DiscoveryTargetBlock> {
    if host.kind != "service" {
        return None;
    }
    // The address is the earlier precondition: an addressless service explains
    // that, not its port.
    if host.host_address.trim().is_empty() {
        return Some(DiscoveryTargetBlock::NoAddress);
    }
    if scrape.port.is_none() {
        return Some(DiscoveryTargetBlock::NoMetricsPort);
    }
    None
}

/// The block over a host's whole effective scrape set, for coverage.
///
/// A missing address or name blocks every scrape of the row, so it wins over a
/// missing metrics port: the renderer never reaches the port when the target
/// itself is unknown. A missing port blocks only the scrapes whose assignment
/// declares none. One renderable scrape means the row is not blocked at all.
///
/// This is the one aggregation a coverage owner may use, for services and
/// address rows alike; it reads each scrape through [`scrape_target_block`], so
/// the reason coverage prints is the reason the renderer refused.
pub(crate) fn scrape_target_block_for_scrapes<'a>(
    host: &DiscoveryHost,
    scrapes: impl IntoIterator<Item = &'a MonitoringScrapeConfig>,
    default_source: TargetSource,
) -> Option<DiscoveryTargetBlock> {
    let mut block = None;
    for scrape in scrapes {
        match scrape_target_block(host, scrape, default_source) {
            Some(found) if found.reason() == CoverageReason::NoTarget => return Some(found),
            Some(found) => block = Some(found),
            // A renderable scrape means the row is not blocked at all.
            None => return None,
        }
    }
    block
}

/// Whether this row is a standalone address target.
fn is_ip_address_host(host: &DiscoveryHost) -> bool {
    host.kind == IP_ADDRESS_DISCOVERY_KIND
}

/// The `piping_host_name` value for a row.
///
/// A device, virtual machine or service row names its host as before. An address
/// row names its own `dns_name` and stays unnamed when the record declares
/// none; the label is always emitted, as the SD label contract requires.
fn host_name_label(host: &DiscoveryHost) -> String {
    if is_ip_address_host(host) {
        host.host_name.trim().to_string()
    } else {
        host.host_name.clone()
    }
}

/// Whether this row owns the `piping_host_id` correlation label.
///
/// A service id and an address id are their own identities, never host ids.
fn owns_host_id(host: &DiscoveryHost) -> bool {
    host.service.is_none() && !is_ip_address_host(host)
}

/// The selected address record's own DNS name, when it declares one.
///
/// An empty `dns_name` is no name: the row's address or the assigned parent's
/// hostname is never substituted for it.
fn ip_address_dns_name(host: &DiscoveryHost) -> Option<&str> {
    let name = host.ip_address.as_ref()?.dns_name.trim();
    (!name.is_empty()).then_some(name)
}

/// The one canonical resolution of an `ip_address` target.
///
/// An address row publishes exactly one of its own facts: its own address (the
/// stored `inet` with the prefix length removed), its own `dns_name`, or its own
/// id. The assigned parent, its VRF and its addresses never contribute, so an
/// interface/tunnel source is refused instead of expanding the selection to
/// other records. The selected source is resolved first, so an unknown target
/// outranks the missing declared port: `NoTargetName` is reported for an
/// unnamed name source even when no port is declared, and only a resolvable
/// source can report `NoMetricsPort`. The metrics port comes only from the
/// declared scrape, and an explicit per-scrape `target` must name this record's
/// own endpoint — anything else would silently replace the selected inventory
/// identity.
///
/// This is the single owner of that decision: the render path below, the
/// explicit-override check and the later assignment write validation all call
/// this function instead of parsing a second time.
pub(crate) fn ip_address_target(
    host: &DiscoveryHost,
    scrape: &MonitoringScrapeConfig,
    default_source: TargetSource,
) -> Result<String, DiscoveryTargetBlock> {
    let Some(ip) = host.ip_address.as_ref() else {
        return Err(DiscoveryTargetBlock::InvalidAddress);
    };
    let Some((address, family)) = bare_ip_address(&host.host_address) else {
        return Err(DiscoveryTargetBlock::InvalidAddress);
    };
    // The family and the CIDR are the record's own facts: a row whose stored
    // address disagrees with them cannot be rendered truthfully.
    if ip.family != family {
        return Err(DiscoveryTargetBlock::InvalidAddress);
    }
    if !ip.cidr.trim().is_empty() {
        match bare_ip_address(&ip.cidr) {
            Some((cidr_address, _)) if cidr_address == address => {}
            _ => return Err(DiscoveryTargetBlock::InvalidAddress),
        }
    }
    // The selected source decides whether there is a target at all, so it is
    // resolved before the endpoint: a name source whose record declares no
    // `dns_name` is an unknown target even when no port is declared either.
    let target = match target_source_for_scrape(scrape, default_source) {
        TargetSource::Address => address.to_string(),
        TargetSource::Name => match ip_address_dns_name(host) {
            Some(name) => name.to_string(),
            None => return Err(DiscoveryTargetBlock::NoTargetName),
        },
        TargetSource::Id => host.host_id.to_string(),
        TargetSource::InterfaceAddresses | TargetSource::TunnelAddresses => {
            return Err(DiscoveryTargetBlock::UnsupportedTargetSource);
        }
    };
    // The declared metrics port is the endpoint. The request `port`, the
    // configured `sd_default_port`, `with_port` and any listener port never
    // supply, replace or remove it for an address row.
    let Some(port) = scrape.port else {
        return Err(DiscoveryTargetBlock::NoMetricsPort);
    };
    if let Some(explicit) = scrape
        .target
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let rendered = append_port(&target, port);
        if explicit != target && explicit != rendered {
            return Err(DiscoveryTargetBlock::TargetOverrideConflict);
        }
    }
    Ok(target)
}

/// Why an `ip_address` scrape renders no target at all.
pub(crate) fn ip_address_target_block(
    host: &DiscoveryHost,
    scrape: &MonitoringScrapeConfig,
    default_source: TargetSource,
) -> Option<DiscoveryTargetBlock> {
    ip_address_target(host, scrape, default_source).err()
}

/// The one render gate over a single scrape.
///
/// `None` means the scrape is renderable and the row kind has no precondition
/// beyond it. A service and an address each keep their own closed reasons, and
/// both are read from here so a coverage owner cannot invent a second decision.
pub(crate) fn scrape_target_block(
    host: &DiscoveryHost,
    scrape: &MonitoringScrapeConfig,
    default_source: TargetSource,
) -> Option<DiscoveryTargetBlock> {
    if host.kind == "service" {
        return service_target_block(host, scrape);
    }
    if is_ip_address_host(host) {
        return ip_address_target_block(host, scrape, default_source);
    }
    None
}

/// Refuse the grouping that would erase an address target's identity.
///
/// `SingleGroup` publishes one group for the whole fleet and strips the
/// per-target address labels, so two records that share an address string but
/// not an identity (the same prefix in two VRFs) would collapse into one entry.
/// The address kind therefore refuses that grouping instead of merging;
/// per-target and field grouping keep the identity labels and stay available.
pub(crate) fn ensure_grouping_preserves_address_identity(
    grouping: GroupingMode,
    hosts: &[DiscoveryHost],
) -> Result<(), AppError> {
    if matches!(grouping, GroupingMode::SingleGroup) && hosts.iter().any(is_ip_address_host) {
        return Err(AppError::Validation(
            "Grouping every target into one group would erase the identity of an address target; \
             use per-target or field grouping"
                .to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn build_discovered_targets_for_scrape_bounded(
    host: &DiscoveryHost,
    scrape: &MonitoringScrapeConfig,
    options: &DiscoveryRequestOptions,
    limit: usize,
) -> Vec<DiscoveredTarget> {
    if scrape.enabled == Some(false) {
        return Vec::new();
    }
    if scrape_target_block(host, scrape, options.target_source).is_some() {
        return Vec::new();
    }

    let (labels, effective_port) = scrape_labels(host, scrape, options);

    let base_targets = base_targets_for_scrape(host, scrape, options.target_source, limit);

    base_targets
        .into_iter()
        .filter_map(|base| discovered_target_from_base(host, &labels, effective_port, base))
        .collect()
}

fn scrape_labels(
    host: &DiscoveryHost,
    scrape: &MonitoringScrapeConfig,
    options: &DiscoveryRequestOptions,
) -> (HashMap<String, String>, Option<u16>) {
    let scheme = scrape
        .scheme
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| options.default_scheme.clone());
    let metrics_path = scrape
        .metrics_path
        .as_deref()
        .map(normalize_metrics_path)
        .unwrap_or_else(|| options.default_metrics_path.clone());
    let port = if host.kind == "service" || is_ip_address_host(host) {
        // The declared metrics port, and only it: a service is scraped at the
        // endpoint its profile declares, and an address row at the port its
        // assignment declares, so neither `with_port` nor the
        // request-level/configured host default port can add or replace it.
        scrape.port
    } else {
        options
            .with_port
            .then(|| scrape.port.or(options.default_port))
            .flatten()
    };
    let job = scrape
        .job
        .clone()
        .or_else(|| default_job_for_host(host, options));

    let mut labels = HashMap::new();
    labels.insert("__scheme__".to_string(), scheme);
    labels.insert("__metrics_path__".to_string(), metrics_path);
    if let Some(job) = job {
        labels.insert("job".to_string(), job.clone());
        labels.insert("piping_job".to_string(), job);
    }
    labels.extend(options.extra_labels.clone());
    if let Some(name) = scrape
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        labels.insert("piping_scrape".to_string(), name.to_string());
    }
    labels.extend(scrape.labels.clone());
    // Provenance of a service endpoint port: it comes from the resolved profile
    // assignment chain (`item_port` else the exporter's declared `default_port`),
    // never from the request `port`, the configured host default or a listener
    // port. The chain is named as one value on purpose — those two rungs are the
    // same assignment decision, and inventing a finer split would promise a
    // distinction the render path does not make.
    if host.kind == "service" && port.is_some() {
        labels.insert(
            "piping_service_port_source".to_string(),
            "assignment".to_string(),
        );
    }
    if is_ip_address_host(host)
        && let Some(ip) = host.ip_address.as_ref()
    {
        // The target's identity is its own record, never the assigned parent:
        // the stable IP id and the VRF keep two equal addresses in different
        // VRFs as two targets, and the family/CIDR are the row's own facts.
        labels.insert("piping_ip_address_id".to_string(), host.host_id.to_string());
        if let Some(family) = match ip.family {
            4 => Some("ipv4"),
            6 => Some("ipv6"),
            _ => None,
        } {
            labels.insert("piping_ip_family".to_string(), family.to_string());
        }
        if let Some(vrf_id) = ip.vrf_id {
            labels.insert("piping_ip_vrf_id".to_string(), vrf_id.to_string());
        }
        if let Some(vrf_name) = ip.vrf_name.as_deref().map(str::trim)
            && !vrf_name.is_empty()
        {
            labels.insert("piping_ip_vrf".to_string(), vrf_name.to_string());
        }
        if !ip.cidr.trim().is_empty() {
            labels.insert("piping_ip_cidr".to_string(), ip.cidr.trim().to_string());
        }
        if port.is_some() {
            labels.insert(
                "piping_ip_port_source".to_string(),
                "assignment".to_string(),
            );
        }
    }
    (labels, port)
}

fn discovered_target_from_base(
    host: &DiscoveryHost,
    base_labels: &HashMap<String, String>,
    port: Option<u16>,
    (base_target, interface_name, channel_address): (String, Option<String>, Option<String>),
) -> Option<DiscoveredTarget> {
    if base_target.trim().is_empty() {
        return None;
    }
    let target = port
        .map(|port| append_port(&base_target, port))
        .unwrap_or_else(|| base_target.clone());
    let mut labels = base_labels.clone();
    labels.insert("piping_target_address".to_string(), base_target);
    if let Some(interface_name) = interface_name {
        labels.insert("piping_interface".to_string(), interface_name);
    }
    if let Some(channel_address) = channel_address.filter(|value| !value.trim().is_empty()) {
        labels.insert("piping_channel_address".to_string(), channel_address);
    }
    Some(DiscoveredTarget {
        target,
        labels,
        host: host.clone(),
    })
}

fn base_targets_for_scrape(
    host: &DiscoveryHost,
    scrape: &MonitoringScrapeConfig,
    default_source: TargetSource,
    limit: usize,
) -> Vec<(String, Option<String>, Option<String>)> {
    // An address row is rendered from its own record only, so the generic
    // override/source matrix below never applies to it: the canonical
    // `ip_address_target` decides, and a conflicting override already refused
    // the scrape in `scrape_target_block`.
    if is_ip_address_host(host) {
        return ip_address_target(host, scrape, default_source)
            .map(|target| vec![(target, None, None)])
            .unwrap_or_default();
    }
    // A service candidate without a usable address never reaches here:
    // `service_target_block` refuses it before any target source is consulted, so
    // no source — a name source included — can substitute for the missing
    // address. The row stays in the candidate scan so coverage can explain it.
    if let Some(target) = scrape
        .target
        .as_deref()
        .map(str::trim)
        .filter(|target| !target.is_empty())
    {
        return vec![(target.to_string(), None, None)];
    }

    match target_source_for_scrape(scrape, default_source) {
        TargetSource::Address => vec![(host.host_address.clone(), None, None)],
        TargetSource::Name => target_name_for_source(host)
            .map(|name| vec![(name, None, None)])
            .unwrap_or_default(),
        TargetSource::Id => vec![(host.host_id.to_string(), None, None)],
        TargetSource::InterfaceAddresses => host
            .interface_addresses
            .iter()
            .filter(|item| !item.address.trim().is_empty() && !item.name.trim().is_empty())
            .take(limit)
            .map(|item| (item.address.clone(), Some(item.name.clone()), None))
            .collect(),
        TargetSource::TunnelAddresses => host
            .tunnel_addresses
            .iter()
            .filter(|item| !item.address.trim().is_empty() && !item.name.trim().is_empty())
            .take(limit)
            .map(|item| {
                (
                    item.address.clone(),
                    Some(item.name.clone()),
                    item.channel_address.clone(),
                )
            })
            .collect(),
    }
}

/// The name a `Name` target source may resolve for this row.
///
/// A service's own name is a service label (`HTTP`), not a host name, so the
/// name source resolves through the device or virtual machine the service is
/// declared on and never invents a name for the service itself. An FHRP group
/// owns addresses but is not a named host: it yields no name target instead of
/// turning its generated label (`ipv4 12`) into one. An address row resolves its
/// own `dns_name` only, and resolves nothing when that name is empty.
fn target_name_for_source(host: &DiscoveryHost) -> Option<String> {
    if is_ip_address_host(host) {
        return ip_address_dns_name(host).map(str::to_string);
    }
    let name = match &host.service {
        Some(service) => match service.parent.kind.as_str() {
            "device" | "virtual_machine" => service.parent.name.as_str(),
            _ => return None,
        },
        None => host.host_name.as_str(),
    };
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

pub(crate) fn target_source_for_scrape(
    scrape: &MonitoringScrapeConfig,
    default_source: TargetSource,
) -> TargetSource {
    match scrape.target_source.as_deref() {
        Some("host_name") | Some("name") => TargetSource::Name,
        Some("host_id") | Some("id") => TargetSource::Id,
        Some("host_address") | Some("address") => TargetSource::Address,
        Some("interface_addresses") | Some("interfaces") => TargetSource::InterfaceAddresses,
        Some("tunnel_addresses") | Some("tunnels") => TargetSource::TunnelAddresses,
        _ => default_source,
    }
}

fn default_job_for_host(host: &DiscoveryHost, options: &DiscoveryRequestOptions) -> Option<String> {
    let mut effective_job = options.default_job.clone();

    if host.kind == "device" {
        if let Some(job) = options.device_job.as_deref() {
            effective_job = Some(job.to_string());
        }
    } else if host.kind == "virtual_machine"
        && let Some(job) = options.vm_job.as_deref()
    {
        effective_job = Some(job.to_string());
    }

    effective_job
}

pub(crate) fn build_target_groups(
    targets: Vec<DiscoveredTarget>,
    grouping: GroupingMode,
    group_fields: &[GroupByField],
    dedup_targets: bool,
    label_groups: &MonitoringSdLabelGroups,
) -> Vec<ServiceDiscoveryTargetGroup> {
    let mut groups_map: HashMap<String, ServiceDiscoveryTargetGroup> = HashMap::new();

    for discovered in targets {
        let mut labels = discovered.labels.clone();

        match grouping {
            GroupingMode::PerTarget => {
                merge_host_labels(&mut labels, &discovered.host, label_groups);
            }
            GroupingMode::SingleGroup => {
                labels.remove("piping_target_address");
                labels.remove("piping_interface");
                labels.remove("piping_channel_address");
            }
            GroupingMode::ByFields => {
                for (key, value) in group_labels_from_host(&discovered.host, group_fields) {
                    labels.insert(key, value);
                }
            }
        }

        let key = stable_label_key(&labels);
        groups_map
            .entry(key)
            .and_modify(|group| group.targets.push(discovered.target.clone()))
            .or_insert_with(|| ServiceDiscoveryTargetGroup {
                targets: vec![discovered.target.clone()],
                labels,
            });
    }

    let mut groups = groups_map.into_values().collect::<Vec<_>>();
    if dedup_targets {
        for group in &mut groups {
            deduplicate_targets(&mut group.targets);
        }
    }

    groups
}

/// Inserts a label only when the value is present and non-empty.
fn insert_present(labels: &mut HashMap<String, String>, key: &str, value: &Option<String>) {
    if let Some(value) = value {
        let value = value.trim();
        if !value.is_empty() {
            labels.insert(key.to_string(), value.to_string());
        }
    }
}

fn merge_host_labels(
    labels: &mut HashMap<String, String>,
    host: &DiscoveryHost,
    groups: &MonitoringSdLabelGroups,
) {
    // Host basics are always emitted so metric and alert expressions can
    // correlate samples back to a stable Piping target. An address row is its
    // own target: its name is its own `dns_name` and stays empty when the record
    // declares none, and its address is the selected record's bare address.
    labels.insert("piping_target_id".to_string(), host.host_id.to_string());
    labels.insert("piping_host_name".to_string(), host_name_label(host));
    labels.insert("piping_target_kind".to_string(), host.kind.clone());
    labels.insert("piping_host_address".to_string(), host.host_address.clone());
    insert_present(labels, "piping_contacts", &host.contacts);

    // A service row's own id and its parent are two different identities: the
    // row id is the service target, the parent is the object that owns the
    // address (or the name), and the inherited site/tenant/role facets belong
    // to the parent. Both identities and the address provenance are therefore
    // always named, so no consumer can read a service id as a host id or the
    // other way round. Device and virtual-machine rows emit none of these.
    if let Some(service) = &host.service {
        labels.insert("piping_service_id".to_string(), host.host_id.to_string());
        labels.insert(
            "piping_service_parent_id".to_string(),
            service.parent.id.to_string(),
        );
        labels.insert(
            "piping_service_parent_kind".to_string(),
            service.parent.kind.clone(),
        );
        if !service.parent.name.trim().is_empty() {
            labels.insert(
                "piping_service_parent_name".to_string(),
                service.parent.name.clone(),
            );
        }
        if let Some(address_source) = service
            .address_source
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            labels.insert(
                "piping_service_address_source".to_string(),
                address_source.to_string(),
            );
        }
    }

    if groups.location {
        insert_present(labels, "piping_site", &host.site_name);
        insert_present(labels, "piping_site_facility", &host.site_facility);
        insert_present(labels, "piping_site_address", &host.site_address);
        insert_present(labels, "piping_site_region", &host.site_region);
        insert_present(labels, "piping_site_group", &host.site_group);
    }

    if groups.tenant {
        insert_present(labels, "piping_tenant", &host.tenant_name);
        insert_present(labels, "piping_tenant_group", &host.tenant_group);
    }

    if groups.role {
        insert_present(labels, "piping_role", &host.role_name);
    }

    if groups.identifiers {
        // `piping_host_id` is the correlation key for host-owned series, so a
        // service row never fills it with its own id: the service carries
        // `piping_service_id`/`piping_service_parent_id` instead, and an address
        // row carries `piping_ip_address_id`; neither is a host id. The facet
        // ids below stay accurate for every kind.
        if owns_host_id(host) {
            labels.insert("piping_host_id".to_string(), host.host_id.to_string());
        }
        if let Some(site_id) = host.site_id {
            labels.insert("piping_site_id".to_string(), site_id.to_string());
        }
        insert_present(labels, "piping_site_slug", &host.site_slug);
        if let Some(tenant_id) = host.tenant_id {
            labels.insert("piping_tenant_id".to_string(), tenant_id.to_string());
        }
        insert_present(labels, "piping_tenant_slug", &host.tenant_slug);
        if let Some(role_id) = host.role_id {
            labels.insert("piping_role_id".to_string(), role_id.to_string());
        }
        insert_present(labels, "piping_role_slug", &host.role_slug);
    }

    if groups.status {
        insert_present(labels, "piping_status", &host.status);
    }

    if groups.hardware {
        insert_present(labels, "piping_platform", &host.platform_name);
        insert_present(labels, "piping_model", &host.model);
        insert_present(labels, "piping_manufacturer", &host.manufacturer);
        insert_present(labels, "piping_serial", &host.serial);
        insert_present(labels, "piping_asset_tag", &host.asset_tag);
        insert_present(labels, "piping_rack", &host.rack);
        insert_present(labels, "piping_cluster", &host.cluster);
    }

    if groups.network {
        insert_present(labels, "piping_primary_ip4", &host.primary_ip4);
        insert_present(labels, "piping_primary_ip6", &host.primary_ip6);
        insert_present(labels, "piping_interfaces", &host.interfaces);
    }

    if groups.description {
        insert_present(labels, "piping_description", &host.description);
        insert_present(labels, "piping_comments", &host.comments);
    }
}

fn group_labels_from_host(
    host: &DiscoveryHost,
    group_fields: &[GroupByField],
) -> HashMap<String, String> {
    let mut labels = HashMap::new();
    for field in group_fields {
        match field {
            GroupByField::Kind => {
                labels.insert("piping_target_kind".to_string(), host.kind.clone());
            }
            GroupByField::Site => {
                insert_name_or_id(
                    &mut labels,
                    "piping_site",
                    host.site_name.as_deref(),
                    "piping_site_id",
                    host.site_id,
                );
            }
            GroupByField::Tenant => {
                insert_name_or_id(
                    &mut labels,
                    "piping_tenant",
                    host.tenant_name.as_deref(),
                    "piping_tenant_id",
                    host.tenant_id,
                );
            }
            GroupByField::Role => {
                insert_name_or_id(
                    &mut labels,
                    "piping_role",
                    host.role_name.as_deref(),
                    "piping_role_id",
                    host.role_id,
                );
            }
            GroupByField::Status => {
                if let Some(status) = &host.status {
                    labels.insert("piping_status".to_string(), status.clone());
                }
            }
        }
    }
    labels
}

fn insert_name_or_id(
    labels: &mut HashMap<String, String>,
    name_key: &str,
    name: Option<&str>,
    id_key: &str,
    id: Option<Uuid>,
) {
    if let Some(name) = name {
        labels.insert(name_key.to_string(), name.to_string());
    } else if let Some(id) = id {
        labels.insert(id_key.to_string(), id.to_string());
    }
}
