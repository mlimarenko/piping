//! Per-host monitoring selection read model for the Connections views.
//!
//! Answers one bounded batch: which requested targets the caller may see, and
//! for each of those the monitoring configuration that decides whether the row
//! shows monitoring at all. It is a server-config read only — the values and
//! their freshness stay with `GET /api/v1/monitoring/host-labels`, and this
//! endpoint never calls Zabbix or Prometheus.

use super::*;

use axum::{
    Extension, Json,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::api::connection_target_visibility::resolve_discovery_visibility;
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::request_context::build_request_context;
use piping_monitoring::domain::MonitoringMetricDescriptor;
use piping_monitoring::domain::host::descriptor_native_ping_source_key;

use super::discovery::resolved_metric_source_types;

/// Hard bound on one batch. The caller batches the visible page; a larger
/// request is a contract violation, not something to truncate silently.
pub(crate) const HOST_METRIC_SELECTIONS_MAX_TARGETS: usize = 50;

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct HostMetricSelectionsQuery {
    /// Target ids (repeated) whose effective monitoring selection is requested.
    #[serde(default)]
    pub target_id: Vec<Uuid>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct HostMetricSelectionsResponse {
    pub hosts: Vec<HostMetricSelection>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct HostMetricSelection {
    pub host_id: Uuid,
    /// Caller-visible target with any effective monitoring configuration.
    pub configured: bool,
    /// Effective `show_in_list` descriptors in configured display order. The
    /// poller samples this list in fair windows, so every descriptor here is
    /// reachable; none is marked unreachable.
    pub metrics: Vec<MonitoringMetricDescriptor>,
    /// Distinct source types whose query source the existing resolver resolves.
    /// Only the type is exposed; never a URL, credential or query option.
    pub resolved_source_types: Vec<String>,
}

/// Read the effective monitoring selection of up to
/// [`HOST_METRIC_SELECTIONS_MAX_TARGETS`] targets.
///
/// Contract: this is the Connections catalogue's read, so it is deliberately
/// host-only (device + virtual machine, [`DiscoveryHostFilters::host_only`]).
/// A typed `ip_address`/`service` target keeps its existing per-target
/// inspector path (`ensure_monitoring_read` + `fetch_host_monitoring_config`)
/// and is never described by this batch: a typed target is out of this
/// endpoint's scope, not an unconfigured host.
///
/// Row visibility is the composed discovery predicate, applied in the SAME
/// multi-id SQL statement that produces the monitoring configuration, so a
/// hidden row cannot authorise another kind through a shared UUID. A hidden,
/// absent or out-of-kind id is answered as the same unconfigured placeholder,
/// so the response cannot disclose row existence, names or counts. A read
/// failure is a request error — the caller fails closed and shows no monitoring.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/host-selections",
    tag = "monitoring",
    params(HostMetricSelectionsQuery),
    responses(
        (status = 200, description = "Effective monitoring selection of the visible requested targets", body = HostMetricSelectionsResponse),
        (status = "4XX", description = "Host selection request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Host selection read failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn host_metric_selections_handler(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> impl IntoResponse {
    let target_ids = match parse_host_metric_selections_query(raw_query) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }

    match host_metric_selections_response(&state, &request_context, &target_ids).await {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Parse the repeated `target_id` parameter.
///
/// The request order and its duplicates are the caller's own contract and are
/// preserved; the hard batch bound is enforced here, before any visibility or
/// discovery read.
pub(crate) fn parse_host_metric_selections_query(
    raw_query: Option<String>,
) -> Result<Vec<Uuid>, AppError> {
    let params = parse_repeated_query_params(raw_query);
    let mut ids = Vec::new();
    for raw in query_values(&params, "target_id") {
        let value = raw.trim();
        if value.is_empty() {
            continue;
        }
        let id = Uuid::parse_str(value).map_err(|_| {
            AppError::Validation("Query parameter `target_id` has an invalid value".to_string())
        })?;
        ids.push(id);
    }
    if ids.len() > HOST_METRIC_SELECTIONS_MAX_TARGETS {
        return Err(AppError::Validation(format!(
            "Query parameter `target_id` must be repeated at most {HOST_METRIC_SELECTIONS_MAX_TARGETS} times"
        )));
    }
    Ok(ids)
}

async fn host_metric_selections_response(
    state: &AppState,
    request_context: &RequestContext,
    target_ids: &[Uuid],
) -> Result<HostMetricSelectionsResponse, AppError> {
    if target_ids.is_empty() {
        return Ok(HostMetricSelectionsResponse { hosts: Vec::new() });
    }

    // One composed visibility decision for the whole batch. Its host leg is the
    // connection-target predicate, and it is handed to the SAME bounded
    // multi-id discovery read that resolves the monitoring configuration, so
    // no row of any other kind can be admitted through a shared UUID.
    let visibility = resolve_discovery_visibility(state, request_context).await?;
    let read_ids = deduplicate_ids(target_ids);

    let filters = DiscoveryHostFilters {
        host_ids: Some(read_ids.clone()),
        fetch_limit: u32::try_from(read_ids.len()).unwrap_or(u32::MAX),
        ..DiscoveryHostFilters::host_only()
    };
    let hosts =
        fetch_discovery_hosts(&state.repositories.discovery, &filters, Some(&visibility)).await?;
    let hosts =
        enrich_hosts_with_monitoring(&state.db_pool, &state.settings.monitoring, hosts).await?;
    let mut hosts_by_id = HashMap::with_capacity(hosts.len());
    for host in hosts {
        hosts_by_id.insert(host.host_id, host);
    }

    let hosts = target_ids
        .iter()
        .map(|host_id| match hosts_by_id.get(host_id) {
            Some(host) => {
                let ping_source_type = host.monitoring.list_ping.as_ref().and_then(|ping| {
                    descriptor_native_ping_source_key(ping)?;
                    ping.source_type.as_ref()
                });
                let mut resolved_source_types = resolved_metric_source_types(state, host);
                if let Some(source_type) = ping_source_type
                    && !resolved_source_types.contains(source_type)
                {
                    resolved_source_types.push(source_type.clone());
                }
                HostMetricSelection {
                    host_id: *host_id,
                    configured: !host.monitoring.metrics.is_empty()
                        || !host.monitoring.scrapes.is_empty()
                        || ping_source_type.is_some(),
                    metrics: host.monitoring.list_metrics().cloned().collect(),
                    resolved_source_types,
                }
            }
            None => HostMetricSelection {
                host_id: *host_id,
                configured: false,
                metrics: Vec::new(),
                resolved_source_types: Vec::new(),
            },
        })
        .collect();

    Ok(HostMetricSelectionsResponse { hosts })
}

fn deduplicate_ids(target_ids: &[Uuid]) -> Vec<Uuid> {
    let mut seen = HashSet::with_capacity(target_ids.len());
    target_ids
        .iter()
        .copied()
        .filter(|id| seen.insert(*id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{HOST_METRIC_SELECTIONS_MAX_TARGETS, parse_host_metric_selections_query};
    use uuid::Uuid;

    #[test]
    fn selection_query_keeps_request_order_and_duplicates() {
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();
        let ids = parse_host_metric_selections_query(Some(format!(
            "target_id=%20{first}%20&target_id={second}&target_id={first}"
        )))
        .expect("repeated ids parse");
        assert_eq!(ids, vec![first, second, first]);
    }

    #[test]
    fn selection_query_rejects_an_over_bound_batch() {
        let id = Uuid::now_v7();
        let raw = (0..=HOST_METRIC_SELECTIONS_MAX_TARGETS)
            .map(|_| format!("target_id={id}"))
            .collect::<Vec<_>>()
            .join("&");
        assert!(parse_host_metric_selections_query(Some(raw)).is_err());
    }

    #[test]
    fn selection_query_rejects_a_malformed_id() {
        assert!(parse_host_metric_selections_query(Some("target_id=not-a-uuid".to_string())).is_err());
    }

    #[test]
    fn selection_query_ignores_blank_values() {
        let id = Uuid::now_v7();
        let ids = parse_host_metric_selections_query(Some(format!("target_id=&target_id={id}")))
            .expect("blank values are ignored");
        assert_eq!(ids, vec![id]);
    }
}
