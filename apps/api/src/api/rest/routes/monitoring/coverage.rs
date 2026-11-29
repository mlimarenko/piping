//! Profile-assignment coverage.
//!
//! Read-only: it reuses the service-discovery read model and render path, so
//! the fleet view reports exactly the hosts, scrapes and labels that
//! `/api/v1/monitoring/sd/preview` renders for the same filters. The extra
//! value is provenance (`assignment_id` / `assignment_name` per target),
//! duplicate detection, and a stable reason for every host without a scrape.

use std::collections::HashMap;

use axum::{
    Extension, Json,
    extract::{RawQuery, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::api::connection_target_visibility::resolve_discovery_visibility;
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use crate::contexts::config::domain::MonitoringSdLabelGroups;
use crate::contexts::config::infrastructure::persistence::SqlxMonitoringSdLabelSettingsRepository;
use piping_monitoring::application::coverage::{
    CoverageAssignmentInfo, CoverageAssignmentSummary, CoverageDuplicate, CoverageHostEvidence,
    CoverageHostResult, CoverageReason, CoverageReasonTotals, CoverageResult, CoverageState,
    CoverageTarget, CoverageTotals, build_coverage,
};
use piping_monitoring::application::read_model::{
    collect_scope_ids, discovery_hosts_from_rows, effective_profile_assignments_for_host,
    enrich_hosts_with_monitoring_on, profile_assignment_matches_host,
};
use piping_monitoring::domain::{DiscoveryHost, MonitoringScrapeConfig};
use piping_monitoring::infrastructure::persistence::{
    self as monitoring_persistence, HostScopeIds, ProfileAssignment,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::DiscoveryVisibility;
use piping_inventory_domain::inventory::infrastructure::persistence::SqlxDiscoveryRepository;

use super::discovery::{
    DiscoveryRequestOptions, SD_BATCH_SIZE, apply_sd_device_status_filter,
    apply_sd_site_status_filter, build_discovered_targets_for_scrape_bounded,
    scrape_target_block_for_scrapes, sd_scan_limit, sd_target_budget,
};
use super::*;

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CoverageTargetResponse {
    pub assignment_id: Uuid,
    /// Operator-visible profile name the assignment selected, nullable when the
    /// profile has no name.
    pub assignment_name: Option<String>,
    pub exporter_slug: String,
    pub assignment_scope_type: String,
    pub assignment_scope_id: Option<Uuid>,
    pub job: Option<String>,
    pub target: String,
    pub labels: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CoverageHostResponse {
    pub host_id: Uuid,
    pub host_name: String,
    /// Inventory kind of the candidate: `device`, `virtual_machine`, `service`
    /// or `ip_address`.
    pub kind: String,
    pub status: Option<String>,
    /// `covered`, `no_scrape`, `duplicate` or `filtered`.
    pub state: String,
    /// Stable snake_case explanation: `no_assignment`, `disabled_assignment`,
    /// `status_filtered`, `site_status_filtered`, `no_target` or
    /// `no_metrics_port`. `no_metrics_port` names an addressable service or an
    /// explicitly selected `ip_address` whose effective assignment declares no
    /// metrics port. `no_target` covers the render owner's other refusals (no
    /// usable address, no own `dns_name` for a name source, an unsupported
    /// source or a conflicting explicit target). A service or address row whose
    /// parent is dangling or unknown is dropped before coverage sees it. Null
    /// for covered and duplicate rows.
    pub reason: Option<String>,
    pub scrapes: usize,
    pub targets: Vec<CoverageTargetResponse>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CoverageDuplicateOccurrenceResponse {
    pub assignment_id: Uuid,
    pub exporter_slug: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CoverageDuplicateResponse {
    pub job: Option<String>,
    pub target: String,
    pub assignments: Vec<CoverageDuplicateOccurrenceResponse>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CoverageAssignmentSummaryResponse {
    pub assignment_id: Uuid,
    /// Operator-visible profile name (`monitoring_profile.name`), nullable when
    /// the profile has no name.
    pub name: Option<String>,
    pub profile_slug: String,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
    pub matched_hosts: usize,
    pub targets: usize,
    pub duplicates: usize,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CoverageTotalsResponse {
    pub hosts_total: usize,
    pub covered: usize,
    pub no_scrape: usize,
    pub duplicate: usize,
    pub filtered: usize,
}

/// Stable per-reason counts over every visible candidate host.
///
/// One field per canonical [`CoverageReason`]; hosts with a scrape are counted
/// under none of them.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CoverageReasonTotalsResponse {
    pub no_assignment: usize,
    pub disabled_assignment: usize,
    pub status_filtered: usize,
    pub site_status_filtered: usize,
    pub no_target: usize,
    /// Addressable `service` or explicitly selected `ip_address` candidates
    /// whose effective assignment declares no metrics port, so they emit no
    /// target.
    pub no_metrics_port: usize,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct MonitoringCoverageResponse {
    pub hosts: Vec<CoverageHostResponse>,
    /// Fleet totals over every visible host, unaffected by `state`.
    pub totals: CoverageTotalsResponse,
    pub assignments: Vec<CoverageAssignmentSummaryResponse>,
    pub duplicates: Vec<CoverageDuplicateResponse>,
    /// Number of hosts matching the request before host pagination; the `state`
    /// filter is applied here, so this is the honest page total.
    pub total: usize,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct CoverageHostQuery {
    /// Restrict the fleet view to one candidate id: a device, virtual machine,
    /// service or explicitly selected IP.
    pub host_id: Option<Uuid>,
    /// Restrict the host page to one coverage state: `covered`, `no_scrape`,
    /// `duplicate` or `filtered`. Applied before pagination; `totals` stay
    /// fleet-wide. An unknown value is rejected with 400.
    pub state: Option<String>,
}

/// Fleet coverage for profile assignments.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/coverage",
    tag = "monitoring",
    params(ServiceDiscoveryQuery, CoverageHostQuery),
    responses(
        (status = 200, description = "Per-host scrape coverage, assignment summaries and duplicate job/target pairs", body = MonitoringCoverageResponse),
        (status = "4XX", description = "Coverage request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Coverage request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn monitoring_coverage_handler(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: axum::http::HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let query = match parse_service_discovery_query(raw_query.clone()) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let params = parse_repeated_query_params(raw_query);
    let host_id = match parse_optional_query_param::<Uuid>(&params, "host_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let state_filter = match parse_coverage_state_filter(&params) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    let visibility = match resolve_discovery_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let options = match DiscoveryRequestOptions::from_query(&query, &state) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    match resolve_monitoring_candidates(&state, &options, host_id, Some(&visibility)).await {
        Ok(resolution) => {
            let matching_hosts = resolution
                .coverage
                .hosts
                .iter()
                .filter(|host| state_filter.is_none_or(|requested| host.state == requested))
                .collect::<Vec<_>>();
            let (hosts, total) = page_hosts(&matching_hosts, &options);
            (
                StatusCode::OK,
                Json(MonitoringCoverageResponse {
                    hosts,
                    totals: totals_response(resolution.coverage.totals),
                    assignments: resolution
                        .coverage
                        .assignments
                        .iter()
                        .map(assignment_summary_response)
                        .collect(),
                    duplicates: resolution
                        .coverage
                        .duplicates
                        .iter()
                        .map(duplicate_response)
                        .collect(),
                    total,
                    limit: options.page.limit,
                    offset: options.page.offset,
                }),
            )
                .into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

fn parse_coverage_state_filter(
    params: &HashMap<String, Vec<String>>,
) -> Result<Option<CoverageState>, AppError> {
    let Some(value) = query_scalar(params, "state") else {
        return Ok(None);
    };
    CoverageState::parse(value.trim()).map(Some).ok_or_else(|| {
        AppError::Validation(
            "Query parameter `state` must be one of `covered`, `no_scrape`, `duplicate` or `filtered`"
                .to_string(),
        )
    })
}

/// Everything a human discovery or coverage response needs to explain the same
/// visible fleet.
///
/// The bounded candidate scan, the reason classification and the rendered
/// targets live here once: the coverage view pages `coverage` (every candidate,
/// reason and duplicate included), while the preview pages the hosts whose
/// post-filter eligibility (`scrapes` or `metrics`) keeps them renderable.
pub(crate) struct MonitoringCandidateResolution {
    /// Status allow-list settings the snapshot was classified with.
    pub(crate) label_settings: MonitoringSdLabelGroups,
    /// Candidates the status allow-lists keep, enriched with monitoring config.
    pub(crate) active_hosts: Vec<DiscoveryHost>,
    /// Canonical coverage over every visible candidate, including exclusions.
    pub(crate) coverage: CoverageResult,
    /// Candidate-count budget this request was resolved under.
    pub(crate) scan_limit: u32,
    /// Materialized-target ceiling used while explaining the fleet.
    pub(crate) target_budget: usize,
}

/// One bounded, repeatable-read view of the caller's visible discovery fleet.
///
/// The status classification is resolved here once: `filtered_reasons` names
/// every visible candidate the SD status allow-lists exclude, which keeps
/// "matched but not scrape eligible" explainable without loading the estate's
/// profile assignments. Consumers that also need the enriched monitoring
/// configuration build it on top of `candidates`, as the coverage view does.
pub(crate) struct MonitoringCandidateSnapshot {
    /// Status allow-list settings the snapshot was classified with.
    pub(crate) label_settings: MonitoringSdLabelGroups,
    /// Every visible candidate in scan order, status-filtered hosts included.
    pub(crate) candidates: Vec<DiscoveryHost>,
    /// Canonical exclusion reason per host the status allow-lists removed.
    pub(crate) filtered_reasons: HashMap<Uuid, CoverageReason>,
    /// Candidate-count budget this request was resolved under.
    pub(crate) scan_limit: u32,
    /// Materialized-target ceiling used while explaining the fleet.
    pub(crate) target_budget: usize,
}

/// Open the read-only, repeatable-read transaction one monitoring snapshot
/// needs.
///
/// Separate statements could otherwise publish a total for a fleet state that
/// never existed, so callers run their whole read inside this transaction.
pub(crate) async fn begin_monitoring_snapshot<'a>(
    state: &'a AppState,
) -> Result<Transaction<'a, Postgres>, AppError> {
    let mut tx = state
        .db_pool
        .begin()
        .await
        .map_err(AppError::DatabaseSource)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(AppError::DatabaseSource)?;
    Ok(tx)
}

/// Scan the caller's visible candidates under the configured budgets and
/// classify them against the SD status allow-lists.
///
/// This is the single owner of the candidate scan: the coverage view, the human
/// discovery preview and the target-rule draft preview all run it. A scan that
/// exceeds `sd_scan_limit` fails the whole request; it never returns a truncated
/// fleet that would make a matched-host count dishonest.
pub(crate) async fn scan_monitoring_candidates(
    connection: &mut PgConnection,
    state: &AppState,
    options: &DiscoveryRequestOptions,
    host_id: Option<Uuid>,
    visibility: Option<&DiscoveryVisibility>,
) -> Result<MonitoringCandidateSnapshot, AppError> {
    let scan_limit = sd_scan_limit(state);
    let target_budget = sd_target_budget(state);

    let label_settings = SqlxMonitoringSdLabelSettingsRepository::get_on(&mut *connection).await?;

    let mut base_filters = options.filters.clone();
    base_filters.fetch_offset = 0;
    if host_id.is_some() {
        base_filters.host_id = host_id;
    }

    // The scoped fleet including status-filtered hosts: status allow-lists are
    // deliberately not applied here, because the response must explain why a
    // host that the preview hides is not scraped.
    let mut candidates = Vec::new();
    let mut scanned = 0u32;
    loop {
        let remaining = scan_limit.saturating_sub(scanned);
        base_filters.fetch_limit = SD_BATCH_SIZE.min(remaining.saturating_add(1));
        base_filters.fetch_offset = scanned;
        let rows = SqlxDiscoveryRepository::list_discovery_hosts_on(
            &mut *connection,
            &base_filters,
            visibility,
        )
        .await?;
        if rows.len() as u32 > remaining {
            // A partial scan cannot support a truthful total, so the whole
            // request fails instead of returning a silently truncated fleet.
            return Err(AppError::Validation(
                "Service discovery scan budget exceeded".to_string(),
            ));
        }
        let count = rows.len() as u32;
        candidates.extend(discovery_hosts_from_rows(rows));
        scanned += count;
        if count < base_filters.fetch_limit {
            break;
        }
    }

    let (device_ids, site_ids) = if candidates.is_empty() {
        (HashMap::new(), HashMap::new())
    } else {
        // Two membership queries separate "excluded by the device status
        // allow-list" from "excluded by the site status allow-list". Both sets
        // are subsets of the counted candidates, so the candidate budget also
        // bounds them.
        let membership_limit = (candidates.len() as u32).saturating_add(1);
        let mut device_filters = base_filters.clone();
        device_filters.fetch_offset = 0;
        device_filters.fetch_limit = membership_limit;
        apply_sd_device_status_filter(&mut device_filters, &label_settings);
        let mut site_filters = base_filters.clone();
        site_filters.fetch_offset = 0;
        site_filters.fetch_limit = membership_limit;
        apply_sd_site_status_filter(&mut site_filters, &label_settings);

        let device_hosts = SqlxDiscoveryRepository::list_discovery_hosts_on(
            &mut *connection,
            &device_filters,
            visibility,
        )
        .await?;
        let site_hosts = SqlxDiscoveryRepository::list_discovery_hosts_on(
            &mut *connection,
            &site_filters,
            visibility,
        )
        .await?;
        if device_hosts.len() > candidates.len() || site_hosts.len() > candidates.len() {
            return Err(AppError::Internal(
                "Coverage status allow-list resolved hosts outside the scoped candidate set"
                    .to_string(),
            ));
        }
        (
            device_hosts
                .into_iter()
                .map(|host| (host.host_id, ()))
                .collect::<HashMap<_, _>>(),
            site_hosts
                .into_iter()
                .map(|host| (host.host_id, ()))
                .collect::<HashMap<_, _>>(),
        )
    };

    let mut filtered_reasons = HashMap::new();
    for host in &candidates {
        if !device_ids.contains_key(&host.host_id) {
            filtered_reasons.insert(host.host_id, CoverageReason::StatusFiltered);
        } else if !site_ids.contains_key(&host.host_id) {
            filtered_reasons.insert(host.host_id, CoverageReason::SiteStatusFiltered);
        }
    }

    Ok(MonitoringCandidateSnapshot {
        label_settings,
        candidates,
        filtered_reasons,
        scan_limit,
        target_budget,
    })
}

pub(crate) async fn resolve_monitoring_candidates(
    state: &AppState,
    options: &DiscoveryRequestOptions,
    host_id: Option<Uuid>,
    visibility: Option<&DiscoveryVisibility>,
) -> Result<MonitoringCandidateResolution, AppError> {
    // One read-only snapshot serves the candidate scan, the membership queries,
    // the enrichment and the assignment projection.
    let mut tx = begin_monitoring_snapshot(state).await?;
    let MonitoringCandidateSnapshot {
        label_settings,
        candidates,
        filtered_reasons,
        scan_limit,
        target_budget,
    } = scan_monitoring_candidates(&mut tx, state, options, host_id, visibility).await?;

    let mut active_hosts = Vec::new();
    for host in &candidates {
        if !filtered_reasons.contains_key(&host.host_id) {
            active_hosts.push(host.clone());
        }
    }

    let active_hosts =
        enrich_hosts_with_monitoring_on(&mut tx, &state.settings.monitoring, active_hosts).await?;

    let candidate_assignments = if candidates.is_empty() {
        Vec::new()
    } else {
        let (host_ids, site_ids, tenant_ids, role_ids) = collect_scope_ids(&candidates);
        monitoring_persistence::fetch_profile_assignment_candidates_for_hosts(
            &mut *tx,
            HostScopeIds {
                host_ids: &host_ids,
                site_ids: &site_ids,
                tenant_ids: &tenant_ids,
                role_ids: &role_ids,
            },
        )
        .await?
    };

    let assignments = candidate_assignments
        .iter()
        .map(|assignment| CoverageAssignmentInfo {
            assignment_id: assignment.id,
            name: Some(assignment.profile_name.clone()),
            profile_slug: assignment.profile_slug.clone(),
            scope_type: assignment.scope_type.clone(),
            scope_id: assignment.scope_id,
        })
        .collect::<Vec<_>>();

    let mut active_by_id = HashMap::new();
    for host in &active_hosts {
        active_by_id.insert(host.host_id, host);
    }

    let mut materialized_targets = 0usize;
    let mut evidence = Vec::with_capacity(candidates.len());
    for host in &candidates {
        let mut matching_assignment_ids = Vec::new();
        for assignment in &candidate_assignments {
            if profile_assignment_matches_host(host, assignment)
                && !matching_assignment_ids.contains(&assignment.id)
            {
                matching_assignment_ids.push(assignment.id);
            }
        }
        let filtered_reason = filtered_reasons.get(&host.host_id).copied();
        let Some(active_host) = active_by_id.get(&host.host_id) else {
            evidence.push(CoverageHostEvidence {
                host_id: host.host_id,
                host_name: host.host_name.clone(),
                kind: host.kind.clone(),
                status: host.status.clone(),
                filtered_reason,
                matching_assignment_ids,
                enabled_assignment_ids: Vec::new(),
                target_block: None,
                targets: Vec::new(),
            });
            continue;
        };

        let effective_assignments =
            effective_profile_assignments_for_host(active_host, &candidate_assignments);
        if effective_assignments.len() != active_host.monitoring.scrapes.len() {
            return Err(AppError::Internal(
                "Coverage assignment resolution diverged from the service-discovery read model"
                    .to_string(),
            ));
        }
        // Render every effective profile item through the same conversion the
        // service-discovery read model applies, so coverage cannot drift.
        let mut targets = Vec::new();
        let mut enabled_assignment_ids = Vec::new();
        for assignment in &effective_assignments {
            if !enabled_assignment_ids.contains(&assignment.id) {
                enabled_assignment_ids.push(assignment.id);
            }
            let remaining = target_budget.saturating_sub(materialized_targets);
            let discovered = coverage_targets_for_scrape(
                active_host,
                assignment,
                &assignment.to_scrape(),
                options,
                remaining.saturating_add(1),
            );
            if discovered.len() > remaining {
                // The reasons and duplicate pairs cannot be truthful for an
                // unrendered target, so the request fails as a whole.
                return Err(AppError::Validation(
                    "Service discovery target budget exceeded".to_string(),
                ));
            }
            materialized_targets += discovered.len();
            targets.extend(discovered);
        }

        // An enabled assignment that rendered nothing names the precondition the
        // render owner refused it on, for a service and for an address row
        // alike: "no declared metrics port", "no usable address" and an address
        // row's own closed reasons instead of one vague `no_target`. The
        // aggregation reads the render gate itself, and a device or virtual
        // machine has no such precondition, so it stays `no_target`.
        let target_block = if targets.is_empty() {
            let scrapes = effective_assignments
                .iter()
                .map(ProfileAssignment::to_scrape)
                .collect::<Vec<MonitoringScrapeConfig>>();
            scrape_target_block_for_scrapes(active_host, &scrapes, options.target_source)
        } else {
            None
        };

        evidence.push(CoverageHostEvidence {
            host_id: active_host.host_id,
            host_name: active_host.host_name.clone(),
            kind: active_host.kind.clone(),
            status: active_host.status.clone(),
            filtered_reason: None,
            matching_assignment_ids,
            enabled_assignment_ids,
            target_block,
            targets,
        });
    }

    let coverage = build_coverage(&evidence, &assignments);
    tx.commit().await.map_err(AppError::DatabaseSource)?;
    Ok(MonitoringCandidateResolution {
        label_settings,
        active_hosts,
        coverage,
        scan_limit,
        target_budget,
    })
}

fn coverage_targets_for_scrape(
    host: &DiscoveryHost,
    assignment: &ProfileAssignment,
    scrape: &MonitoringScrapeConfig,
    options: &DiscoveryRequestOptions,
    limit: usize,
) -> Vec<CoverageTarget> {
    build_discovered_targets_for_scrape_bounded(host, scrape, options, limit)
        .into_iter()
        .map(|discovered| CoverageTarget {
            assignment_id: assignment.id,
            assignment_name: Some(assignment.profile_name.clone()),
            exporter_slug: assignment.exporter_slug.clone(),
            assignment_scope_type: assignment.scope_type.clone(),
            assignment_scope_id: assignment.scope_id,
            job: discovered.labels.get("job").cloned(),
            target: discovered.target,
            labels: discovered.labels,
        })
        .collect()
}

fn page_hosts(
    hosts: &[&CoverageHostResult],
    options: &DiscoveryRequestOptions,
) -> (Vec<CoverageHostResponse>, usize) {
    let total = hosts.len();
    let offset = options.page.offset as usize;
    let limit = options.page.limit as usize;
    let page = hosts
        .iter()
        .skip(offset.min(total))
        .take(limit)
        .map(|host| host_response(host))
        .collect();
    (page, total)
}

fn host_response(host: &CoverageHostResult) -> CoverageHostResponse {
    CoverageHostResponse {
        host_id: host.host_id,
        host_name: host.host_name.clone(),
        kind: host.kind.clone(),
        status: host.status.clone(),
        state: host.state.as_str().to_string(),
        reason: host.reason.map(|reason| reason.as_str().to_string()),
        scrapes: host.scrapes,
        targets: host.targets.iter().map(target_response).collect(),
    }
}

fn target_response(target: &CoverageTarget) -> CoverageTargetResponse {
    CoverageTargetResponse {
        assignment_id: target.assignment_id,
        assignment_name: target.assignment_name.clone(),
        exporter_slug: target.exporter_slug.clone(),
        assignment_scope_type: target.assignment_scope_type.clone(),
        assignment_scope_id: target.assignment_scope_id,
        job: target.job.clone(),
        target: target.target.clone(),
        labels: target.labels.clone(),
    }
}

fn duplicate_response(duplicate: &CoverageDuplicate) -> CoverageDuplicateResponse {
    CoverageDuplicateResponse {
        job: duplicate.job.clone(),
        target: duplicate.target.clone(),
        assignments: duplicate
            .assignments
            .iter()
            .map(|occurrence| CoverageDuplicateOccurrenceResponse {
                assignment_id: occurrence.assignment_id,
                exporter_slug: occurrence.exporter_slug.clone(),
            })
            .collect(),
    }
}

fn assignment_summary_response(
    summary: &CoverageAssignmentSummary,
) -> CoverageAssignmentSummaryResponse {
    CoverageAssignmentSummaryResponse {
        assignment_id: summary.assignment_id,
        name: summary.name.clone(),
        profile_slug: summary.profile_slug.clone(),
        scope_type: summary.scope_type.clone(),
        scope_id: summary.scope_id,
        matched_hosts: summary.matched_hosts,
        targets: summary.targets,
        duplicates: summary.duplicates,
    }
}

fn totals_response(totals: CoverageTotals) -> CoverageTotalsResponse {
    CoverageTotalsResponse {
        hosts_total: totals.hosts_total,
        covered: totals.covered,
        no_scrape: totals.no_scrape,
        duplicate: totals.duplicate,
        filtered: totals.filtered,
    }
}

pub(crate) fn reason_totals_response(totals: CoverageReasonTotals) -> CoverageReasonTotalsResponse {
    CoverageReasonTotalsResponse {
        no_assignment: totals.no_assignment,
        disabled_assignment: totals.disabled_assignment,
        status_filtered: totals.status_filtered,
        site_status_filtered: totals.site_status_filtered,
        no_target: totals.no_target,
        no_metrics_port: totals.no_metrics_port,
    }
}
