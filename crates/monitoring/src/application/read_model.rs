//! Host read-model assembly: fetch discovered hosts and enrich them with
//! their effective (scope-resolved) exporter scrapes, metric descriptors, and
//! query sources. Consumed by the service-discovery render path, per-target
//! config lookups, and the observability poller.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use piping_inventory_domain::config::MonitoringConfig;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::{
    DiscoveryHostFilters, DiscoveryVisibility, IP_ADDRESS_DISCOVERY_KIND,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    DiscoveryRepository, SqlxDiscoveryRepository,
};

use super::super::domain::correlation::correlation_match_for_source;
use super::super::domain::host::{
    DiscoveryHost, HostMonitoringConfig, ManagedHostBinding, MonitoringMetricDescriptor,
    MonitoringQuerySourceConfig, descriptor_native_ping_max_age_seconds,
    is_prometheus_compatible_source_type, metric_descriptor_has_query_source,
    native_ping_availability_descriptor,
};
use super::super::infrastructure::persistence::{
    self, HostOverrideResolved, HostScopeIds, MetricQueryRecord, MetricSetAssignment,
    MetricSetItem, ProfileAssignment, QuerySourceAssignment,
};

pub async fn fetch_discovery_hosts(
    discovery: &SqlxDiscoveryRepository,
    filters: &DiscoveryHostFilters,
    visibility: Option<&DiscoveryVisibility>,
) -> Result<Vec<DiscoveryHost>, AppError> {
    let rows = discovery.list_discovery_hosts(filters, visibility).await?;
    Ok(discovery_hosts_from_rows(rows))
}

pub fn discovery_hosts_from_rows(
    rows: Vec<piping_inventory_domain::inventory::domain::DiscoveryHostRow>,
) -> Vec<DiscoveryHost> {
    rows.into_iter()
        .map(|row| DiscoveryHost {
            host_id: row.host_id,
            host_name: row.host_name,
            host_address: row.host_address,
            kind: row.kind,
            service: row.service,
            ip_address: row.ip_address,
            site_id: row.site_id,
            site_name: row.site_name,
            site_slug: row.site_slug,
            tenant_id: row.tenant_id,
            tenant_name: row.tenant_name,
            tenant_slug: row.tenant_slug,
            role_id: row.role_id,
            role_name: row.role_name,
            role_slug: row.role_slug,
            status: row.status,
            platform_name: row.platform_name,
            platform_id: row.platform_id,
            model: row.model,
            manufacturer: row.manufacturer,
            serial: row.serial,
            asset_tag: row.asset_tag,
            primary_ip4: row.primary_ip4,
            primary_ip6: row.primary_ip6,
            interfaces: row.interfaces,
            interface_addresses: row.interface_addresses,
            tunnel_addresses: row.tunnel_addresses,
            contacts: row.contacts,
            description: row.description,
            comments: row.comments,
            site_facility: row.site_facility,
            site_address: row.site_address,
            site_region: row.site_region,
            site_group: row.site_group,
            tenant_group: row.tenant_group,
            rack: row.rack,
            cluster: row.cluster,
            tags: row.tags,
            monitoring: HostMonitoringConfig::default(),
        })
        .collect()
}

/// Descriptors paired with the metric query they came from.
///
/// The id is what makes deduplication and override application identity-based
/// rather than text-based: two queries can render the same PromQL and still be
/// different rows an operator configured separately.
type IdentifiedMetrics = Vec<(Option<Uuid>, MonitoringMetricDescriptor)>;

/// Everything the per-host assembly needs, fetched once for the whole fleet.
///
/// Exists so the assembly below can be a plain function of its inputs. The
/// precedence rules it applies — metric set over exporter default, host
/// override over both — are the part worth testing, and they were unreachable
/// from a test while they lived inside a function that opens a database.
struct HostEnrichmentInputs<'a> {
    effective_profiles: HashMap<Uuid, Vec<ProfileAssignment>>,
    metric_queries: HashMap<Uuid, Vec<MetricQueryRecord>>,
    query_source_assignments: Vec<QuerySourceAssignment>,
    metric_set_assignments: Vec<MetricSetAssignment>,
    metric_set_items: HashMap<Uuid, Vec<MetricSetItem>>,
    default_list_items: Vec<MetricSetItem>,
    host_overrides: &'a HashMap<(Uuid, Uuid), HostOverrideResolved>,
    list_ping_max_age_seconds: Option<u64>,
}

pub async fn enrich_hosts_with_monitoring(
    db_pool: &PgPool,
    monitoring_config: &MonitoringConfig,
    hosts: Vec<DiscoveryHost>,
) -> Result<Vec<DiscoveryHost>, AppError> {
    if hosts.is_empty() {
        return Ok(hosts);
    }
    let mut connection = db_pool.acquire().await.map_err(AppError::DatabaseSource)?;
    enrich_hosts_with_monitoring_on(&mut connection, monitoring_config, hosts).await
}

pub async fn enrich_hosts_with_monitoring_on(
    connection: &mut PgConnection,
    monitoring_config: &MonitoringConfig,
    mut hosts: Vec<DiscoveryHost>,
) -> Result<Vec<DiscoveryHost>, AppError> {
    if hosts.is_empty() {
        return Ok(hosts);
    }
    attach_managed_bindings(&mut *connection, &mut hosts).await?;

    let (host_ids, site_ids, tenant_ids, role_ids) = collect_scope_ids(&hosts);
    let scopes = HostScopeIds {
        host_ids: &host_ids,
        site_ids: &site_ids,
        tenant_ids: &tenant_ids,
        role_ids: &role_ids,
    };
    let profile_assignments =
        persistence::fetch_profile_assignments_for_hosts(&mut *connection, scopes).await?;
    let effective_profiles = effective_profiles_by_host(&hosts, &profile_assignments);
    let exporter_ids = effective_profiles
        .values()
        .flat_map(|assignments| assignments.iter().map(|assignment| assignment.exporter_id))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let metric_queries =
        persistence::fetch_metric_queries_for_exporters(&mut *connection, &exporter_ids).await?;
    let query_source_assignments =
        persistence::fetch_query_source_assignments_for_hosts(&mut *connection, scopes).await?;
    let metric_set_assignments =
        persistence::fetch_metric_set_assignments_for_hosts(&mut *connection, scopes).await?;
    let metric_set_ids = metric_set_assignments
        .iter()
        .map(|assignment| assignment.metric_set_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let metric_set_items =
        persistence::fetch_metric_set_items(&mut *connection, &metric_set_ids).await?;

    // Default-set fallback: hosts with no explicit metric set get every
    // enabled `default_show_in_list` query in addition to the exporter-derived
    // ones. Fetched once per request (fleet-wide), gated by a single config
    // knob so an operator can opt out, and applied additively per host below.
    let default_list_items = if monitoring_config.default_set_fallback_enabled {
        persistence::fetch_default_list_descriptors(&mut *connection).await?
    } else {
        Vec::new()
    };

    let host_overrides =
        persistence::fetch_host_overrides_for_hosts(&mut *connection, &host_ids).await?;
    let inputs = HostEnrichmentInputs {
        effective_profiles,
        metric_queries,
        query_source_assignments,
        metric_set_assignments,
        metric_set_items,
        default_list_items,
        host_overrides: &host_overrides,
        list_ping_max_age_seconds: monitoring_config.list_ping_max_age_seconds,
    };

    Ok(hosts
        .into_iter()
        .map(|host| enrich_one_host(host, &inputs))
        .collect())
}

/// Metrics this host's exporters contribute, as `(all, inspector)`.
fn exporter_derived_metrics(
    host_id: Uuid,
    inputs: &HostEnrichmentInputs<'_>,
) -> (IdentifiedMetrics, IdentifiedMetrics) {
    let mut all = Vec::new();
    let mut inspector = Vec::new();
    let Some(exporters) = inputs.effective_profiles.get(&host_id) else {
        return (all, inspector);
    };
    for assignment in exporters {
        let Some(items) = inputs.metric_queries.get(&assignment.exporter_id) else {
            continue;
        };
        for item in items {
            all.push((Some(item.metric_query_id), item.descriptor.clone()));
            if item.show_in_inspector {
                inspector.push((Some(item.metric_query_id), item.descriptor.clone()));
            }
        }
    }
    (all, inspector)
}

/// Apply the host's explicit metric sets, or the default-list fallback.
///
/// These are alternatives, not layers: an explicit set is an operator decision
/// and replaces the inspector list outright, while the fallback only adds to
/// what the exporters already produced.
fn apply_metric_sets_or_exporter_defaults(
    host: &DiscoveryHost,
    inputs: &HostEnrichmentInputs<'_>,
    query_sources: &[MonitoringQuerySourceConfig],
    all_metrics: &mut IdentifiedMetrics,
    inspector_metrics: &mut IdentifiedMetrics,
) {
    let matching = effective_metric_set_assignments(host, &inputs.metric_set_assignments);
    if matching.is_empty() {
        // Additive fallback to every `default_show_in_list = true` query. Dedup
        // by id so an exporter-derived descriptor does not shadow a
        // default-list item with the same query text but a different identity.
        for item in &inputs.default_list_items {
            if !metric_descriptor_has_query_source(&item.descriptor, query_sources) {
                continue;
            }
            if !all_metrics
                .iter()
                .any(|(id, _)| *id == Some(item.metric_query_id))
            {
                all_metrics.push((Some(item.metric_query_id), item.descriptor.clone()));
            }
        }
        return;
    }

    inspector_metrics.clear();
    for assignment in matching {
        let Some(items) = inputs.metric_set_items.get(&assignment.metric_set_id) else {
            continue;
        };
        for item in items {
            if item.show_in_inspector {
                inspector_metrics.push((Some(item.metric_query_id), item.descriptor.clone()));
            }
            // A metric set is an explicit operator choice. Its per-item display
            // flags must override exporter defaults for the same metric query
            // instead of being dropped by identity deduplication.
            upsert_metric_descriptor(all_metrics, item.metric_query_id, item.descriptor.clone());
        }
    }
}

/// Attach every persisted managed binding for the batch in one query. Retired
/// rows stay attached so a managed object is still identified by its binding
/// and fails closed instead of falling back to a name. A binding whose create
/// has not produced a hostid yet is likewise attached with `None`.
async fn attach_managed_bindings(
    connection: &mut PgConnection,
    hosts: &mut [DiscoveryHost],
) -> Result<(), AppError> {
    let host_ids = hosts.iter().map(|host| host.host_id).collect::<Vec<_>>();
    let rows = sqlx::query(
        r#"
        SELECT id, query_source_id, object_kind, object_id, zabbix_hostid, state,
               (retired_at IS NOT NULL) AS retired
        FROM monitoring_host_binding
        WHERE object_id = ANY($1)
        ORDER BY retired_at IS NULL DESC, updated_at DESC
        "#,
    )
    .bind(&host_ids)
    .fetch_all(&mut *connection)
    .await?;
    let mut by_object: HashMap<(String, Uuid), Vec<ManagedHostBinding>> = HashMap::new();
    for row in rows {
        let object_kind: String = row.try_get("object_kind")?;
        let object_id: Uuid = row.try_get("object_id")?;
        by_object
            .entry((object_kind, object_id))
            .or_default()
            .push(ManagedHostBinding {
                query_source_id: row.try_get("query_source_id")?,
                binding_id: row.try_get("id")?,
                zabbix_hostid: row.try_get("zabbix_hostid")?,
                state: row.try_get("state")?,
                retired: row.try_get("retired")?,
            });
    }
    for host in hosts {
        if let Some(bindings) = by_object.remove(&(host.kind.clone(), host.host_id)) {
            host.monitoring.managed_bindings = bindings;
        }
    }
    Ok(())
}

fn enrich_one_host(mut host: DiscoveryHost, inputs: &HostEnrichmentInputs<'_>) -> DiscoveryHost {
    let query_sources = effective_query_sources(&host, &inputs.query_source_assignments);
    let scrapes = inputs
        .effective_profiles
        .get(&host.host_id)
        .map(|assignments| {
            assignments
                .iter()
                .map(ProfileAssignment::to_scrape)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let (mut all_metrics, mut inspector_metrics) = exporter_derived_metrics(host.host_id, inputs);
    apply_metric_sets_or_exporter_defaults(
        &host,
        inputs,
        &query_sources,
        &mut all_metrics,
        &mut inspector_metrics,
    );

    // Single application point for per-host overrides. Precedence:
    // host override > metric_set_item override (already applied by
    // `fetch_metric_set_items` via COALESCE) > metric_query default.
    apply_host_overrides(inputs.host_overrides, host.host_id, &mut all_metrics);
    apply_host_overrides(inputs.host_overrides, host.host_id, &mut inspector_metrics);

    let mut all_metrics: Vec<MonitoringMetricDescriptor> = all_metrics
        .into_iter()
        .map(|(_, descriptor)| descriptor)
        .collect();
    let mut inspector_metrics: Vec<MonitoringMetricDescriptor> = inspector_metrics
        .into_iter()
        .map(|(_, descriptor)| descriptor)
        .collect();

    deduplicate_metrics(&mut all_metrics);
    deduplicate_metrics(&mut inspector_metrics);
    let applied_exporters = applied_exporter_ids(host.host_id, inputs);
    let query_exporter = query_exporter_index(inputs);
    normalize_canonical_availability(&mut all_metrics, &query_exporter, &applied_exporters);
    normalize_canonical_availability(&mut inspector_metrics, &query_exporter, &applied_exporters);
    let list_ping = native_ping_list_descriptor(&query_sources, inputs.list_ping_max_age_seconds);

    let managed_bindings = std::mem::take(&mut host.monitoring.managed_bindings);
    host.monitoring = HostMonitoringConfig {
        scrapes,
        metrics: all_metrics,
        inspector_metrics,
        query_sources,
        managed_bindings,
        list_ping,
    };
    host
}

fn upsert_metric_descriptor(
    metrics: &mut Vec<(Option<Uuid>, MonitoringMetricDescriptor)>,
    metric_query_id: Uuid,
    descriptor: MonitoringMetricDescriptor,
) {
    if let Some((_, existing)) = metrics
        .iter_mut()
        .find(|(id, _)| *id == Some(metric_query_id))
    {
        *existing = descriptor;
        return;
    }

    metrics.push((Some(metric_query_id), descriptor));
}

/// Apply per-host overrides (label/unit/options.display) onto the resolved
/// descriptors of a single host.
///
/// Precedence rule (single source of truth):
///   host override > metric_set_item override > metric_query default
///
/// `metric_set_item` overrides are already folded into the descriptor by
/// `fetch_metric_set_items` (via `COALESCE`), so this step only needs to
/// layer the host override on top.
///
/// `options_override` replaces the `display` subtree of the descriptor's
/// `options` JSON wholesale — a missing field there means "inherit from the
/// descriptor", not "deep-merge with the descriptor's display tree". This
/// matches how the front-end editor surfaces the rule set as one atomic
/// block.
fn apply_host_overrides(
    overrides: &HashMap<(Uuid, Uuid), HostOverrideResolved>,
    host_id: Uuid,
    descriptors: &mut [(Option<Uuid>, MonitoringMetricDescriptor)],
) {
    if overrides.is_empty() {
        return;
    }
    for (metric_query_id, descriptor) in descriptors.iter_mut() {
        let Some(metric_query_id) = *metric_query_id else {
            continue;
        };
        let Some(override_row) = overrides.get(&(host_id, metric_query_id)) else {
            continue;
        };
        if let Some(label) = override_row.label_override.clone() {
            descriptor.label = Some(label);
        }
        if let Some(unit) = override_row.unit_override.clone() {
            descriptor.unit = Some(unit);
        }
        if let Some(display_override) = override_row.options_override.as_ref() {
            // The `options_override` JSON IS the new `display` subtree.
            // Replace the `display` key on the descriptor's options object;
            // reset the options to an empty object if the descriptor's
            // options aren't already an object so the override always lands
            // at `options.display`.
            if !matches!(descriptor.options, Value::Object(_)) {
                descriptor.options = Value::Object(serde_json::Map::new());
            }
            if let Value::Object(map) = &mut descriptor.options {
                map.insert("display".to_string(), display_override.clone());
            }
        }
    }
}

fn deduplicate_metrics(metrics: &mut Vec<MonitoringMetricDescriptor>) {
    // Dedup by `metric_query_id` when present so two enabled queries with the
    // same `query` text but different identities both survive — operators that
    // attach the same query under two ids see both, and per-host overrides
    // (keyed by id) still apply to the surviving descriptor. Synthetic
    // descriptors (no id) fall back to the historical query-text dedup.
    let mut seen_ids = HashSet::<Uuid>::new();
    let mut seen_queries = HashSet::<(String, Option<u64>)>::new();
    metrics.retain(|metric| match metric.metric_query_id {
        Some(id) => seen_ids.insert(id),
        None => seen_queries.insert((
            metric.query.clone(),
            descriptor_native_ping_max_age_seconds(metric),
        )),
    });
}

fn normalize_canonical_availability(
    metrics: &mut Vec<MonitoringMetricDescriptor>,
    query_exporter: &HashMap<Uuid, Uuid>,
    applied_exporters: &HashSet<Uuid>,
) {
    // Availability is a property of a scraped exporter, not of the metric
    // catalog: every preset query is seeded globally, so without this filter a
    // fresh install would pick a seeded availability descriptor from a preset
    // whose exporter was never applied, and render every host "Unknown". A
    // descriptor whose owning exporter is absent from `applied_exporters` is
    // ineligible; a synthetic descriptor (no `metric_query_id`) or an
    // exporter-less query is treated as eligible because no scrape assignment
    // can gate it.
    let is_applied = |metric: &MonitoringMetricDescriptor| {
        metric
            .metric_query_id
            .and_then(|id| query_exporter.get(&id).copied())
            .is_none_or(|exporter_id| applied_exporters.contains(&exporter_id))
    };

    let selected_identity = metrics
        .iter()
        .filter(|metric| metric.semantic.as_deref() == Some("availability") && is_applied(metric))
        .min_by_key(|metric| availability_metric_priority(metric))
        .map(metric_identity);

    metrics.retain(|metric| {
        metric.semantic.as_deref() != Some("availability")
            || selected_identity
                .as_ref()
                .is_some_and(|identity| *identity == metric_identity(metric))
    });
}

/// The only source that may back the native list-ping descriptor.
///
/// It must be the first effective Prometheus-compatible source, persisted
/// (`query_source_id`), carry a nonempty URL and use the approved `host_id`
/// correlation. Anything else means no native query — never the deployment
/// global fallback and never a scrape `up` fallback.
fn native_ping_query_source(
    sources: &[MonitoringQuerySourceConfig],
) -> Option<&MonitoringQuerySourceConfig> {
    let source = sources
        .iter()
        .find(|source| is_prometheus_compatible_source_type(&source.source_type))?;
    if source.query_source_id.is_none()
        || !source
            .query_url
            .as_deref()
            .map(str::trim)
            .is_some_and(|url| !url.is_empty())
        || correlation_match_for_source(&source.options) != "host_id"
    {
        return None;
    }
    Some(source)
}

/// Build the internal native list-ping descriptor from the freshly resolved
/// source slice.
///
/// The ordinary canonical availability descriptor stays in `metrics`, so its
/// list polling and scalar projection keep working unchanged. The returned
/// descriptor is stored separately in `HostMonitoringConfig::list_ping`, never
/// in `metrics` or `inspector_metrics`. With no eligible source it is still
/// emitted, without a source key, so the browser renders gray instead of
/// falling back to scrape `up`.
fn native_ping_list_descriptor(
    query_sources: &[MonitoringQuerySourceConfig],
    max_age_seconds: Option<u64>,
) -> Option<MonitoringMetricDescriptor> {
    let max_age_seconds = max_age_seconds?;
    Some(native_ping_availability_descriptor(
        max_age_seconds,
        native_ping_query_source(query_sources),
    ))
}

/// Map every metric query id that can reach a host's descriptor list to the
/// exporter that owns it: the applied exporters' queries, the assigned metric
/// sets' items, and the fleet-wide default-list fallback. A query without an
/// exporter (for example the Zabbix bundle) is left unmapped.
fn query_exporter_index(inputs: &HostEnrichmentInputs<'_>) -> HashMap<Uuid, Uuid> {
    let mut index = HashMap::new();
    for (exporter_id, records) in &inputs.metric_queries {
        for record in records {
            index.insert(record.metric_query_id, *exporter_id);
        }
    }
    for items in inputs.metric_set_items.values() {
        for item in items {
            if let Some(exporter_id) = item.exporter_id {
                index.insert(item.metric_query_id, exporter_id);
            }
        }
    }
    for item in &inputs.default_list_items {
        if let Some(exporter_id) = item.exporter_id {
            index.insert(item.metric_query_id, exporter_id);
        }
    }
    index
}

/// The exporters actually applied (assigned and enabled) to a host.
fn applied_exporter_ids(host_id: Uuid, inputs: &HostEnrichmentInputs<'_>) -> HashSet<Uuid> {
    inputs
        .effective_profiles
        .get(&host_id)
        .map(|assignments| {
            assignments
                .iter()
                .map(|assignment| assignment.exporter_id)
                .collect()
        })
        .unwrap_or_default()
}

fn metric_identity(metric: &MonitoringMetricDescriptor) -> (Option<Uuid>, String) {
    (metric.metric_query_id, metric.query.clone())
}

fn availability_metric_priority(metric: &MonitoringMetricDescriptor) -> u8 {
    let query = metric.query.to_ascii_lowercase();
    if query.contains("probe_success") || query.contains("ping_loss_ratio") {
        return 0;
    }
    if query == "up"
        || query.starts_with("up{")
        || query.contains("job=\"node\"")
        || query.contains("job='node'")
    {
        return 20;
    }
    10
}

fn effective_profiles_by_host(
    hosts: &[DiscoveryHost],
    assignments: &[ProfileAssignment],
) -> HashMap<Uuid, Vec<ProfileAssignment>> {
    let mut result = HashMap::new();
    for host in hosts {
        result.insert(
            host.host_id,
            effective_profile_assignments_for_host(host, assignments),
        );
    }
    result
}

/// Deterministic precedence rank for profile assignment scopes (lower wins):
/// `host > role > site > tenant > rule > global`.
#[must_use]
pub fn assignment_scope_rank(scope_type: &str) -> u8 {
    match scope_type {
        "connection_target" | "device" | "virtual_machine" | "vm" | "service" | "ip_address"
        | "host" => 0,
        "role" => 1,
        "site" => 2,
        "tenant" => 3,
        "rule" => 4,
        "global" => 5,
        _ => 6,
    }
}

/// Mode tie-breaker rank at equal scope and priority (lower wins):
/// `exclude > override > include`.
#[must_use]
pub fn assignment_mode_rank(mode: &str) -> u8 {
    match mode {
        "exclude" => 0,
        "override" => 1,
        _ => 2,
    }
}

/// Explanation of how one `(exporter_id, job)` bucket resolved on a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileAssignmentDecision {
    pub exporter_id: Uuid,
    pub job: String,
    pub effective_mode: String,
    pub winning_assignment_id: Uuid,
    pub winning_scope_type: String,
    pub winning_priority: i32,
    pub overridden_fields: Vec<String>,
    pub emitted: bool,
}

fn diff_override_fields(base: &ProfileAssignment, winner: &ProfileAssignment) -> Vec<String> {
    let mut changed = Vec::new();
    if base.target != winner.target {
        changed.push("target".to_string());
    }
    if base.item_port.or(base.default_port) != winner.item_port.or(winner.default_port) {
        changed.push("port".to_string());
    }
    if base.item_scheme.as_deref().unwrap_or(&base.default_scheme)
        != winner
            .item_scheme
            .as_deref()
            .unwrap_or(&winner.default_scheme)
    {
        changed.push("scheme".to_string());
    }
    if base
        .item_metrics_path
        .as_deref()
        .unwrap_or(&base.default_metrics_path)
        != winner
            .item_metrics_path
            .as_deref()
            .unwrap_or(&winner.default_metrics_path)
    {
        changed.push("metrics_path".to_string());
    }
    if base.merged_labels() != winner.merged_labels() {
        changed.push("labels".to_string());
    }
    changed
}

/// Resolve enabled profile assignments for one host with deterministic
/// `host > role > site > tenant > rule > global`, `priority desc`,
/// `mode (exclude > override > include)`, `weight desc`, `id asc` precedence,
/// returning both the effective scrape items and per-`(exporter, job)` decisions.
pub fn resolve_profile_assignments_explained(
    host: &DiscoveryHost,
    assignments: &[ProfileAssignment],
) -> (Vec<ProfileAssignment>, Vec<ProfileAssignmentDecision>) {
    use std::cmp::Reverse;
    use std::collections::BTreeMap;

    let matching: Vec<&ProfileAssignment> = assignments
        .iter()
        .filter(|assignment| {
            assignment.enabled
                && assignment.profile_enabled
                && assignment.item_enabled
                && assignment.exporter_enabled
                && profile_assignment_matches_host(host, assignment)
        })
        .collect();

    // Group matching items by `(exporter_id, effective_job)` so `exclude` and
    // `override` affect only the targeted exporter+job and never hide other
    // profiles or other jobs of the same exporter.
    let mut by_bucket: BTreeMap<(Uuid, String), Vec<&ProfileAssignment>> = BTreeMap::new();
    for item in matching {
        by_bucket
            .entry((item.exporter_id, item.effective_job()))
            .or_default()
            .push(item);
    }

    let mut selected = Vec::new();
    let mut decisions = Vec::new();

    for ((exporter_id, job), mut bucket) in by_bucket {
        let has_non_include = bucket.iter().any(|a| a.mode != "include");
        bucket.sort_by_key(|a| {
            (
                assignment_scope_rank(&a.scope_type),
                Reverse(a.priority),
                assignment_mode_rank(&a.mode),
                Reverse(a.weight),
                a.id,
                a.item_sort_order,
                a.item_id,
            )
        });
        let winner = bucket[0];

        if !has_non_include {
            // Pure additive baseline: 100% equivalent to legacy output.
            for item in &bucket {
                selected.push((*item).clone());
            }
            decisions.push(ProfileAssignmentDecision {
                exporter_id,
                job,
                effective_mode: "include".to_string(),
                winning_assignment_id: winner.id,
                winning_scope_type: winner.scope_type.clone(),
                winning_priority: winner.priority,
                overridden_fields: Vec::new(),
                emitted: true,
            });
            continue;
        }

        match winner.mode.as_str() {
            "exclude" => {
                decisions.push(ProfileAssignmentDecision {
                    exporter_id,
                    job,
                    effective_mode: "exclude".to_string(),
                    winning_assignment_id: winner.id,
                    winning_scope_type: winner.scope_type.clone(),
                    winning_priority: winner.priority,
                    overridden_fields: Vec::new(),
                    emitted: false,
                });
            }
            "override" => {
                let baseline = bucket.iter().copied().find(|a| a.mode == "include");
                let overridden_fields = baseline
                    .map(|base| diff_override_fields(base, winner))
                    .unwrap_or_default();
                selected.push(winner.clone());
                decisions.push(ProfileAssignmentDecision {
                    exporter_id,
                    job,
                    effective_mode: "override".to_string(),
                    winning_assignment_id: winner.id,
                    winning_scope_type: winner.scope_type.clone(),
                    winning_priority: winner.priority,
                    overridden_fields,
                    emitted: true,
                });
            }
            _ => {
                // Winning `include` (e.g. a host-level include beating a global exclude):
                // emit all includes that strictly outrank the highest-precedence exclude/override.
                let winner_rank = (
                    assignment_scope_rank(&winner.scope_type),
                    Reverse(winner.priority),
                );
                for item in &bucket {
                    let rank = (
                        assignment_scope_rank(&item.scope_type),
                        Reverse(item.priority),
                    );
                    if item.mode == "include" && rank == winner_rank {
                        selected.push((*item).clone());
                    }
                }
                decisions.push(ProfileAssignmentDecision {
                    exporter_id,
                    job,
                    effective_mode: "include".to_string(),
                    winning_assignment_id: winner.id,
                    winning_scope_type: winner.scope_type.clone(),
                    winning_priority: winner.priority,
                    overridden_fields: Vec::new(),
                    emitted: true,
                });
            }
        }
    }

    selected.sort_by_key(|assignment| {
        (
            assignment.exporter_slug.clone(),
            assignment.id,
            assignment.item_sort_order,
            assignment.item_id,
        )
    });
    (selected, decisions)
}

/// Enabled assignments that apply to one host, in the order service discovery
/// renders them.
///
/// The coverage preview passes its candidate set — which includes disabled
/// rows — through this same function, so its effective scrape selection cannot
/// drift from [`enrich_hosts_with_monitoring`].
pub fn effective_profile_assignments_for_host(
    host: &DiscoveryHost,
    assignments: &[ProfileAssignment],
) -> Vec<ProfileAssignment> {
    resolve_profile_assignments_explained(host, assignments).0
}

fn effective_metric_set_assignments(
    host: &DiscoveryHost,
    assignments: &[MetricSetAssignment],
) -> Vec<MetricSetAssignment> {
    let mut selected = assignments
        .iter()
        .filter(|assignment| {
            assignment_matches_host(host, &assignment.scope_type, assignment.scope_id)
        })
        .cloned()
        .collect::<Vec<_>>();
    selected.sort_by_key(|assignment| {
        (
            scope_precedence(&assignment.scope_type),
            assignment.weight,
            assignment.id,
        )
    });
    selected
}

fn effective_query_sources(
    host: &DiscoveryHost,
    assignments: &[QuerySourceAssignment],
) -> Vec<MonitoringQuerySourceConfig> {
    let mut selected = assignments
        .iter()
        .filter(|assignment| {
            assignment_matches_host(host, &assignment.scope_type, assignment.scope_id)
        })
        .cloned()
        .collect::<Vec<_>>();
    selected.sort_by_key(|assignment| {
        (
            scope_precedence(&assignment.scope_type),
            assignment.weight,
            assignment.id,
        )
    });

    // Walk highest precedence first. The first assignment retained for a
    // source type is its effective override, while the resulting cross-type
    // order remains meaningful to compatible-source consumers that use
    // `.find()` (for example Prometheus vs VictoriaMetrics).
    let mut seen_source_types = HashSet::new();
    selected
        .into_iter()
        .rev()
        .filter(|assignment| {
            seen_source_types.insert(assignment.source.source_type.to_ascii_lowercase())
        })
        .map(|assignment| assignment.source)
        .collect()
}

/// Whether one effective profile row applies to a host.
///
/// This is the single predicate owner for both sources. A rule-derived row is
/// decided by its typed match; a manual row delegates to
/// [`assignment_matches_host`] unchanged, so manual scoping keeps exactly the
/// behaviour it had. The service-discovery read model and the coverage view
/// both call this function, which is what keeps them from drifting.
#[must_use]
pub fn profile_assignment_matches_host(
    host: &DiscoveryHost,
    assignment: &ProfileAssignment,
) -> bool {
    match &assignment.source {
        Some(source) => source.match_.matches(host),
        None => assignment_matches_host(host, &assignment.scope_type, assignment.scope_id),
    }
}

/// Whether a manual assignment scope covers a discovery host.
///
/// Object scopes (`device`, `virtual_machine`, `vm`, `service`, `ip_address`)
/// bind the row's OWN id and require the row's kind, so a service id never
/// matches as a host, a parent host id never matches a service row, and an
/// address is reached only by an `ip_address` assignment naming its own id.
/// `connection_target` names a connection target, which only a device or a
/// virtual machine can be, so a service or an address row is never scraped as a
/// fake one. Site/tenant/role scopes use the facets the row carries — for a
/// service row those are its parent's, which is why a parent-scoped assignment
/// still reaches the service while a parent-object assignment does not; an
/// address row carries only its own tenant, never the assigned parent's.
pub fn assignment_matches_host(
    host: &DiscoveryHost,
    scope_type: &str,
    scope_id: Option<Uuid>,
) -> bool {
    match scope_type {
        "global" => true,
        "site" => scope_id == host.site_id,
        "tenant" => scope_id == host.tenant_id,
        "role" => scope_id == host.role_id,
        "connection_target" => {
            matches!(host.kind.as_str(), "device" | "virtual_machine")
                && scope_id == Some(host.host_id)
        }
        "device" => host.kind == "device" && scope_id == Some(host.host_id),
        "virtual_machine" | "vm" => {
            host.kind == "virtual_machine" && scope_id == Some(host.host_id)
        }
        "service" => host.kind == "service" && scope_id == Some(host.host_id),
        IP_ADDRESS_DISCOVERY_KIND => {
            host.kind == IP_ADDRESS_DISCOVERY_KIND && scope_id == Some(host.host_id)
        }
        _ => false,
    }
}

pub fn scope_precedence(scope_type: &str) -> u32 {
    match scope_type {
        "global" => 0,
        "tenant" => 10,
        "site" => 20,
        "role" => 30,
        "device"
        | "virtual_machine"
        | "vm"
        | "connection_target"
        | "service"
        | IP_ADDRESS_DISCOVERY_KIND => 40,
        _ => 0,
    }
}

/// Distinct host, site, tenant and role ids gathered from discovery hosts.
///
/// `host_ids` holds each row's own id, so object-level scopes (including
/// `service` and `ip_address`) can be resolved in one batched query; a service
/// row contributes its service id plus the site/tenant/role facets it inherits
/// from its parent, while an address row contributes its own id and its own
/// tenant only. Two addresses with the same address text stay two ids.
pub type ScopeIds = (Vec<Uuid>, Vec<Uuid>, Vec<Uuid>, Vec<Uuid>);

pub fn collect_scope_ids(hosts: &[DiscoveryHost]) -> ScopeIds {
    let mut host_ids = HashSet::new();
    let mut site_ids = HashSet::new();
    let mut tenant_ids = HashSet::new();
    let mut role_ids = HashSet::new();
    for host in hosts {
        host_ids.insert(host.host_id);
        if let Some(id) = host.site_id {
            site_ids.insert(id);
        }
        if let Some(id) = host.tenant_id {
            tenant_ids.insert(id);
        }
        if let Some(id) = host.role_id {
            role_ids.insert(id);
        }
    }
    (
        host_ids.into_iter().collect(),
        site_ids.into_iter().collect(),
        tenant_ids.into_iter().collect(),
        role_ids.into_iter().collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::super::super::domain::host::{
        descriptor_native_ping_source_key, native_ping_source_key,
    };
    use super::*;
    use piping_inventory_domain::inventory::domain::{
        DiscoveryIpAddress, DiscoveryIpAddressParent, DiscoveryServiceIdentity,
        DiscoveryServiceParent,
    };

    fn availability_descriptor(id: Uuid, query: &str) -> MonitoringMetricDescriptor {
        MonitoringMetricDescriptor {
            name: query.to_string(),
            label: Some("Availability".to_string()),
            query: query.to_string(),
            unit: None,
            value_type: Some("state".to_string()),
            widget_type: Some("badge".to_string()),
            description: None,
            source_type: Some("prometheus".to_string()),
            query_type: Some("promql".to_string()),
            options: Value::Object(Default::default()),
            show_in_list: true,
            list_render: "auto".to_string(),
            metric_query_id: Some(id),
            category: None,
            semantic: Some("availability".to_string()),
        }
    }

    #[test]
    fn normalize_canonical_availability_prefers_the_probe_descriptor_over_node_up() {
        let node_exporter = Uuid::from_u128(101);
        let probe_exporter = Uuid::from_u128(102);
        let node_id = Uuid::from_u128(1);
        let probe_id = Uuid::from_u128(2);
        let mut metrics = vec![
            MonitoringMetricDescriptor {
                name: "load".to_string(),
                label: Some("Load".to_string()),
                query: "node_load1".to_string(),
                unit: None,
                value_type: Some("number".to_string()),
                widget_type: Some("stat".to_string()),
                description: None,
                source_type: Some("prometheus".to_string()),
                query_type: Some("promql".to_string()),
                options: Value::Object(Default::default()),
                show_in_list: true,
                list_render: "value".to_string(),
                metric_query_id: Some(Uuid::from_u128(3)),
                category: None,
                semantic: None,
            },
            availability_descriptor(node_id, "up{job=\"node\"}"),
            availability_descriptor(probe_id, "probe_success{job=\"probe\"}"),
        ];
        let query_exporter = HashMap::from([(node_id, node_exporter), (probe_id, probe_exporter)]);
        let applied = HashSet::from([node_exporter, probe_exporter]);

        normalize_canonical_availability(&mut metrics, &query_exporter, &applied);

        let availability = metrics
            .iter()
            .filter(|metric| metric.semantic.as_deref() == Some("availability"))
            .collect::<Vec<_>>();
        assert_eq!(availability.len(), 1);
        assert_eq!(availability[0].query, "probe_success{job=\"probe\"}");
        assert!(metrics.iter().any(|metric| metric.query == "node_load1"));
    }

    #[test]
    fn normalize_canonical_availability_ignores_availability_from_an_unapplied_exporter() {
        // The node exporter is applied, the probe exporter sits in the catalog
        // but is never scraped. Node `up` must win, and the probe availability
        // descriptor must not survive to render every host "Unknown".
        let node_exporter = Uuid::from_u128(101);
        let probe_exporter = Uuid::from_u128(102);
        let node_id = Uuid::from_u128(1);
        let probe_id = Uuid::from_u128(2);
        let mut metrics = vec![
            availability_descriptor(node_id, "up{job=\"node\"}"),
            availability_descriptor(probe_id, "probe_success{job=\"probe\"}"),
        ];
        let query_exporter = HashMap::from([(node_id, node_exporter), (probe_id, probe_exporter)]);
        let applied = HashSet::from([node_exporter]);

        normalize_canonical_availability(&mut metrics, &query_exporter, &applied);

        let availability = metrics
            .iter()
            .filter(|metric| metric.semantic.as_deref() == Some("availability"))
            .collect::<Vec<_>>();
        assert_eq!(availability.len(), 1);
        assert_eq!(availability[0].query, "up{job=\"node\"}");
        assert!(
            !metrics
                .iter()
                .any(|metric| metric.query.contains("probe_success")),
            "an availability descriptor from an unapplied exporter must be dropped"
        );
    }

    #[test]
    fn normalize_canonical_availability_drops_availability_when_no_exporter_is_applied() {
        let node_exporter = Uuid::from_u128(101);
        let node_id = Uuid::from_u128(1);
        let mut metrics = vec![
            availability_descriptor(node_id, "up{job=\"node\"}"),
            descriptor_with("CPU", "%", Value::Object(Default::default())),
        ];
        let query_exporter = HashMap::from([(node_id, node_exporter)]);

        normalize_canonical_availability(&mut metrics, &query_exporter, &HashSet::new());

        assert!(
            !metrics
                .iter()
                .any(|metric| metric.semantic.as_deref() == Some("availability")),
            "no applied exporter means no canonical availability, not a stale one"
        );
        assert_eq!(metrics.len(), 1);
    }

    fn native_ping_source(
        id: Option<Uuid>,
        source_type: &str,
        url: Option<&str>,
        match_strategy: &str,
    ) -> MonitoringQuerySourceConfig {
        MonitoringQuerySourceConfig {
            query_source_id: id,
            name: Some("metrics".to_string()),
            source_type: source_type.to_string(),
            query_url: url.map(str::to_string),
            credential_secret_id: None,
            timeout_ms: None,
            options: serde_json::json!({
                "correlation": {"label": "piping_target_id", "match": match_strategy},
            }),
        }
    }

    #[test]
    fn native_ping_is_internal_and_keeps_the_registered_availability() {
        let sources = vec![native_ping_source(
            Some(Uuid::from_u128(2)),
            "victoriametrics",
            Some("https://vm.example/api/v1/query"),
            "host_id",
        )];
        let ping = native_ping_list_descriptor(&sources, Some(120))
            .expect("the opt-in marker descriptor is emitted");
        let mut load = descriptor_with("Load", "%", Value::Object(Default::default()));
        load.show_in_list = true;
        let config = HostMonitoringConfig {
            metrics: vec![
                availability_descriptor(Uuid::from_u128(3), "up{job=\"node\"}"),
                load,
            ],
            list_ping: Some(ping),
            ..HostMonitoringConfig::default()
        };

        assert_eq!(config.metrics.len(), 2);
        assert_eq!(
            config.metrics[0].query, "up{job=\"node\"}",
            "the registered availability keeps its list and scalar path"
        );
        let ping = config
            .list_metrics()
            .last()
            .expect("the canonical list iterator exposes the ping");
        assert_eq!(config.list_metrics().count(), 3);
        assert_eq!(ping.query, "ping_loss_ratio[120s]");
        assert_eq!(ping.semantic.as_deref(), Some("availability"));
        assert_eq!(ping.source_type.as_deref(), Some("victoriametrics"));
        assert_eq!(ping.name, "Ping", "browser metricKey uses the name");
        assert_eq!(ping.label.as_deref(), Some("Ping"));
        assert!(
            ping.metric_query_id.is_none(),
            "the descriptor is synthetic"
        );
        assert_eq!(descriptor_native_ping_max_age_seconds(ping), Some(120));
        let source_key = ping
            .options
            .get("native_ping_source_key")
            .and_then(Value::as_str)
            .expect("source binding key");
        assert!(!source_key.is_empty());
        assert!(
            !source_key.contains("vm.example"),
            "the key must not expose the raw URL"
        );
    }

    #[test]
    fn native_ping_is_inert_until_the_instance_opts_in() {
        let sources = vec![native_ping_source(
            Some(Uuid::from_u128(2)),
            "victoriametrics",
            Some("https://vm.example/api/v1/query"),
            "host_id",
        )];

        assert!(native_ping_list_descriptor(&sources, None).is_none());
    }

    #[test]
    fn native_ping_requires_the_first_persisted_prometheus_source_with_host_id() {
        let cases = [
            (
                native_ping_source(
                    None,
                    "victoriametrics",
                    Some("https://vm.example"),
                    "host_id",
                ),
                true,
            ),
            (
                native_ping_source(
                    Some(Uuid::from_u128(2)),
                    "victoriametrics",
                    Some("  "),
                    "host_id",
                ),
                true,
            ),
            (
                native_ping_source(
                    Some(Uuid::from_u128(2)),
                    "victoriametrics",
                    Some("https://vm.example"),
                    "host_address",
                ),
                true,
            ),
            (
                native_ping_source(
                    Some(Uuid::from_u128(2)),
                    "zabbix",
                    Some("https://zabbix.example"),
                    "host_id",
                ),
                false,
            ),
            (
                native_ping_source(Some(Uuid::from_u128(2)), "prometheus", None, "host_id"),
                true,
            ),
        ];
        for (source, include_later_prometheus_source) in cases {
            let mut sources = vec![source];
            if include_later_prometheus_source {
                sources.push(native_ping_source(
                    Some(Uuid::from_u128(4)),
                    "victoriametrics",
                    Some("https://later.example"),
                    "host_id",
                ));
            }

            let ping = native_ping_list_descriptor(&sources, Some(120))
                .expect("the opt-in marker descriptor is still emitted");

            assert!(
                descriptor_native_ping_source_key(&ping).is_none(),
                "an ineligible first source has no binding key and no later fallback"
            );
        }
    }

    #[test]
    fn enrichment_binds_native_ping_to_the_resolved_source_slice() {
        let host_id = Uuid::from_u128(10);
        let overrides = HashMap::new();
        let mut inputs = inputs_with_queries(host_id, Uuid::from_u128(20), Vec::new(), &overrides);
        inputs.query_source_assignments = vec![QuerySourceAssignment {
            id: Uuid::from_u128(1),
            source: MonitoringQuerySourceConfig {
                query_source_id: Some(Uuid::from_u128(2)),
                name: Some("metrics".to_string()),
                source_type: "victoriametrics".to_string(),
                query_url: Some("https://vm.example/api/v1/query".to_string()),
                credential_secret_id: None,
                timeout_ms: None,
                options: serde_json::json!({
                    "correlation": {"label": "piping_target_id", "match": "host_id"},
                }),
            },
            scope_type: "global".to_string(),
            scope_id: None,
            weight: 0,
        }];
        inputs.list_ping_max_age_seconds = Some(120);
        let host = bare_host(host_id);
        assert!(
            host.monitoring.query_sources.is_empty(),
            "the bug input has no pre-resolved sources"
        );

        let enriched = enrich_one_host(host, &inputs);

        assert_eq!(enriched.monitoring.query_sources.len(), 1);
        let ping = enriched
            .monitoring
            .list_ping
            .as_ref()
            .expect("enrichment emits the internal ping descriptor");
        assert_eq!(ping.source_type.as_deref(), Some("victoriametrics"));
        assert!(
            descriptor_native_ping_source_key(ping).is_some(),
            "the descriptor is bound to the freshly resolved source, not the empty input host"
        );
        assert!(
            enriched.monitoring.metrics.is_empty(),
            "the internal descriptor never enters the live metric collection"
        );
    }

    #[test]
    fn native_ping_source_key_changes_with_the_bound_source() {
        let first = native_ping_source(
            Some(Uuid::from_u128(2)),
            "victoriametrics",
            Some("https://vm.example/api/v1/query"),
            "host_id",
        );
        let same = first.clone();
        let other_url = native_ping_source(
            Some(Uuid::from_u128(2)),
            "victoriametrics",
            Some("https://other.example/api/v1/query"),
            "host_id",
        );
        let other_id = native_ping_source(
            Some(Uuid::from_u128(3)),
            "victoriametrics",
            Some("https://vm.example/api/v1/query"),
            "host_id",
        );

        let key = native_ping_source_key(&first).expect("key");
        assert_eq!(native_ping_source_key(&same), Some(key.clone()));
        assert_ne!(native_ping_source_key(&other_url), Some(key.clone()));
        assert_ne!(native_ping_source_key(&other_id), Some(key));
    }

    fn descriptor_with(label: &str, unit: &str, options: Value) -> MonitoringMetricDescriptor {
        MonitoringMetricDescriptor {
            name: "test".to_string(),
            label: Some(label.to_string()),
            query: "up".to_string(),
            unit: Some(unit.to_string()),
            value_type: Some("number".to_string()),
            widget_type: Some("stat".to_string()),
            description: None,
            source_type: Some("prometheus".to_string()),
            query_type: Some("promql".to_string()),
            options,
            show_in_list: false,
            list_render: "auto".to_string(),
            metric_query_id: None,
            category: None,
            semantic: None,
        }
    }

    /// A host with nothing filled in but its id.
    ///
    /// Written out rather than derived from `Default`: a `DiscoveryHost` with a
    /// nil id is not a meaningful value, and giving the domain type a
    /// `Default` would let one be constructed by accident in production code.
    fn bare_host(host_id: Uuid) -> DiscoveryHost {
        DiscoveryHost {
            host_id,
            host_name: "host".to_string(),
            host_address: "10.0.0.1".to_string(),
            kind: "device".to_string(),
            service: None,
            ip_address: None,
            site_id: None,
            site_name: None,
            site_slug: None,
            tenant_id: None,
            tenant_name: None,
            tenant_slug: None,
            role_id: None,
            role_name: None,
            role_slug: None,
            status: None,
            platform_name: None,
            platform_id: None,
            model: None,
            manufacturer: None,
            serial: None,
            asset_tag: None,
            primary_ip4: None,
            primary_ip6: None,
            interfaces: None,
            interface_addresses: Vec::new(),
            tunnel_addresses: Vec::new(),
            contacts: None,
            description: None,
            comments: None,
            site_facility: None,
            site_address: None,
            site_region: None,
            site_group: None,
            tenant_group: None,
            rack: None,
            cluster: None,
            tags: Vec::new(),
            monitoring: HostMonitoringConfig::default(),
        }
    }

    /// A `service` discovery row: its own id, its parent's identity, and the
    /// parent's inherited facets when the caller sets them.
    fn service_host(service_id: Uuid, parent_id: Uuid) -> DiscoveryHost {
        DiscoveryHost {
            kind: "service".to_string(),
            service: Some(DiscoveryServiceIdentity {
                parent: DiscoveryServiceParent {
                    id: parent_id,
                    name: "parent".to_string(),
                    kind: "device".to_string(),
                },
                address_source: Some("service_ipaddress".to_string()),
            }),
            ..bare_host(service_id)
        }
    }

    #[test]
    fn service_scope_binds_the_service_id_and_never_the_parent_host() {
        let service_id = Uuid::from_u128(11);
        let parent_id = Uuid::from_u128(12);
        let mut service = service_host(service_id, parent_id);

        assert!(assignment_matches_host(
            &service,
            "service",
            Some(service_id)
        ));
        assert!(!assignment_matches_host(
            &service,
            "service",
            Some(parent_id)
        ));
        assert!(!assignment_matches_host(
            &service,
            "device",
            Some(service_id)
        ));
        assert!(!assignment_matches_host(
            &service,
            "device",
            Some(parent_id)
        ));
        assert!(!assignment_matches_host(
            &service,
            "virtual_machine",
            Some(parent_id)
        ));
        // Inheritance: the service carries its parent's site/tenant/role, so
        // those scopes (but not the parent object) reach the service.
        service.site_id = Some(Uuid::from_u128(13));
        service.tenant_id = Some(Uuid::from_u128(14));
        service.role_id = Some(Uuid::from_u128(15));
        assert!(assignment_matches_host(&service, "site", service.site_id));
        assert!(assignment_matches_host(
            &service,
            "tenant",
            service.tenant_id
        ));
        assert!(assignment_matches_host(&service, "role", service.role_id));
        assert_eq!(scope_precedence("service"), 40);
        assert_eq!(
            scope_precedence("service"),
            scope_precedence("connection_target")
        );
    }

    /// `connection_target` names a connection target, so only a row that really
    /// is one (a device or a virtual machine) can match it. Without the kind
    /// bound a service would be scraped as a fake connection target under its own
    /// service id.
    #[test]
    fn connection_target_scope_matches_host_kinds_only() {
        let service_id = Uuid::from_u128(41);
        let service = service_host(service_id, Uuid::from_u128(42));
        assert!(!assignment_matches_host(
            &service,
            "connection_target",
            Some(service_id)
        ));

        let device = bare_host(Uuid::from_u128(43));
        assert!(assignment_matches_host(
            &device,
            "connection_target",
            Some(device.host_id)
        ));

        let mut vm = bare_host(Uuid::from_u128(44));
        vm.kind = "virtual_machine".to_string();
        assert!(assignment_matches_host(
            &vm,
            "connection_target",
            Some(vm.host_id)
        ));
        assert!(!assignment_matches_host(
            &vm,
            "connection_target",
            Some(service_id)
        ));
    }

    #[test]
    fn service_scope_reaches_only_its_own_profile_assignment() {
        let service_id = Uuid::from_u128(21);
        let parent_id = Uuid::from_u128(22);
        let service = service_host(service_id, parent_id);
        let mut parent_scoped =
            profile_assignment(Uuid::from_u128(23), Uuid::from_u128(24), "parent", 9100);
        parent_scoped.scope_type = "device".to_string();
        parent_scoped.scope_id = Some(parent_id);
        let mut service_scoped =
            profile_assignment(Uuid::from_u128(25), Uuid::from_u128(26), "service", 9110);
        service_scoped.scope_type = "service".to_string();
        service_scoped.scope_id = Some(service_id);

        let effective =
            effective_profile_assignments_for_host(&service, &[parent_scoped, service_scoped]);

        assert_eq!(effective.len(), 1);
        assert_eq!(effective[0].scope_type, "service");
        assert_eq!(effective[0].scope_id, Some(service_id));
        assert_eq!(effective[0].item_port, Some(9110));
    }

    #[test]
    fn collect_scope_ids_keeps_service_ids_and_inherited_facets() {
        let service_id = Uuid::from_u128(31);
        let mut service = service_host(service_id, Uuid::from_u128(32));
        service.site_id = Some(Uuid::from_u128(33));
        service.tenant_id = Some(Uuid::from_u128(34));
        service.role_id = Some(Uuid::from_u128(35));

        let (host_ids, site_ids, tenant_ids, role_ids) =
            collect_scope_ids(std::slice::from_ref(&service));

        assert_eq!(host_ids, vec![service_id]);
        assert_eq!(site_ids, vec![service.site_id.unwrap()]);
        assert_eq!(tenant_ids, vec![service.tenant_id.unwrap()]);
        assert_eq!(role_ids, vec![service.role_id.unwrap()]);
    }

    /// An address row: its own id and typed facts, the assigned parent it may
    /// carry, and its own tenant.
    fn ip_address_host(ip_id: Uuid, parent_id: Uuid, address: &str, vrf_id: Uuid) -> DiscoveryHost {
        DiscoveryHost {
            host_address: address.to_string(),
            kind: "ip_address".to_string(),
            ip_address: Some(DiscoveryIpAddress {
                cidr: format!("{address}/24"),
                family: 4,
                dns_name: String::new(),
                vrf_id: Some(vrf_id),
                vrf_name: Some("vrf".to_string()),
                assigned_parent: Some(DiscoveryIpAddressParent {
                    id: parent_id,
                    kind: "device".to_string(),
                    name: "parent".to_string(),
                }),
            }),
            ..bare_host(ip_id)
        }
    }

    /// An `ip_address` scope binds the address's own id and kind. The parent
    /// object, a connection target, a device/VM and a service never select it,
    /// and the address is never reachable as one of those rows.
    #[test]
    fn ip_address_scope_binds_the_address_id_and_no_host_scope() {
        let ip_id = Uuid::from_u128(51);
        let parent_id = Uuid::from_u128(52);
        let mut host = ip_address_host(ip_id, parent_id, "192.0.2.10", Uuid::from_u128(53));

        assert!(assignment_matches_host(&host, "ip_address", Some(ip_id)));
        assert!(!assignment_matches_host(
            &host,
            "ip_address",
            Some(parent_id)
        ));
        for scope_type in [
            "connection_target",
            "device",
            "virtual_machine",
            "vm",
            "service",
        ] {
            assert!(
                !assignment_matches_host(&host, scope_type, Some(ip_id))
                    && !assignment_matches_host(&host, scope_type, Some(parent_id)),
                "`{scope_type}` must not select an address row"
            );
        }
        assert_eq!(scope_precedence("ip_address"), 40);

        // Only the address's own tenant exists on the row; the assigned
        // parent's site/role are never invented for it.
        host.tenant_id = Some(Uuid::from_u128(54));
        assert!(assignment_matches_host(&host, "tenant", host.tenant_id));
        assert!(!assignment_matches_host(
            &host,
            "tenant",
            Some(Uuid::from_u128(55))
        ));
        assert!(!assignment_matches_host(
            &host,
            "site",
            Some(Uuid::from_u128(56))
        ));
        assert!(!assignment_matches_host(
            &host,
            "role",
            Some(Uuid::from_u128(57))
        ));
    }

    /// The same address text in two VRFs is two rows with two ids, and the
    /// batched scope resolution keeps both. A parent id is not a scope id.
    #[test]
    fn collect_scope_ids_keeps_same_address_in_distinct_vrfs_apart() {
        let mut first = ip_address_host(
            Uuid::from_u128(61),
            Uuid::from_u128(71),
            "192.0.2.10",
            Uuid::from_u128(81),
        );
        first.tenant_id = Some(Uuid::from_u128(91));
        let mut second = ip_address_host(
            Uuid::from_u128(62),
            Uuid::from_u128(72),
            "192.0.2.10",
            Uuid::from_u128(82),
        );
        second.tenant_id = Some(Uuid::from_u128(92));

        let (mut host_ids, site_ids, mut tenant_ids, role_ids) =
            collect_scope_ids(&[first, second]);
        host_ids.sort();
        tenant_ids.sort();

        assert_eq!(host_ids, vec![Uuid::from_u128(61), Uuid::from_u128(62)]);
        assert!(site_ids.is_empty());
        assert_eq!(tenant_ids, vec![Uuid::from_u128(91), Uuid::from_u128(92)]);
        assert!(role_ids.is_empty());
    }

    fn profile_assignment(
        id: Uuid,
        exporter_id: Uuid,
        target: &str,
        port: i32,
    ) -> ProfileAssignment {
        ProfileAssignment {
            id,
            profile_id: Uuid::from_u128(id.as_u128()),
            profile_slug: "node".to_string(),
            profile_name: target.to_string(),
            scope_type: "global".to_string(),
            scope_id: None,
            weight: 0,
            mode: "include".to_string(),
            priority: 0,
            enabled: true,
            profile_enabled: true,
            exporter_enabled: true,
            target: Some(target.to_string()),
            exporter_id,
            exporter_name: "node".to_string(),
            exporter_slug: "node".to_string(),
            item_id: Uuid::from_u128(id.as_u128() + 1),
            default_job: "node".to_string(),
            default_scheme: "http".to_string(),
            default_port: Some(9100),
            default_metrics_path: "/metrics".to_string(),
            default_target_source: "primary_ip".to_string(),
            item_job: None,
            item_scheme: None,
            item_port: Some(port),
            item_metrics_path: None,
            item_enabled: true,
            item_sort_order: 0,
            exporter_labels: HashMap::new(),
            item_labels: HashMap::new(),
            source: None,
        }
    }

    fn query_source_assignment(
        id: Uuid,
        name: &str,
        source_type: &str,
        scope_type: &str,
        scope_id: Option<Uuid>,
        weight: i32,
    ) -> QuerySourceAssignment {
        QuerySourceAssignment {
            id,
            source: MonitoringQuerySourceConfig {
                query_source_id: None,
                name: Some(name.to_string()),
                source_type: source_type.to_string(),
                query_url: Some(format!("http://{name}.example/api/v1/query")),
                credential_secret_id: None,
                timeout_ms: Some(5000),
                options: Value::Object(Default::default()),
            },
            scope_type: scope_type.to_string(),
            scope_id,
            weight,
        }
    }

    fn inputs_with_queries(
        host_id: Uuid,
        exporter_id: Uuid,
        queries: Vec<MetricQueryRecord>,
        overrides: &HashMap<(Uuid, Uuid), HostOverrideResolved>,
    ) -> HostEnrichmentInputs<'_> {
        let mut effective_profiles = HashMap::new();
        effective_profiles.insert(
            host_id,
            vec![ProfileAssignment {
                id: Uuid::from_u128(900),
                profile_id: Uuid::from_u128(901),
                profile_slug: "node".to_string(),
                profile_name: "Node exporter".to_string(),
                scope_type: "host".to_string(),
                scope_id: Some(host_id),
                weight: 0,
                mode: "include".to_string(),
                priority: 0,
                enabled: true,
                profile_enabled: true,
                exporter_enabled: true,
                target: None,
                exporter_id,
                exporter_name: "node".to_string(),
                exporter_slug: "node".to_string(),
                item_id: Uuid::from_u128(902),
                default_job: "node".to_string(),
                default_scheme: "http".to_string(),
                default_port: Some(9100),
                default_metrics_path: "/metrics".to_string(),
                default_target_source: "primary_ip".to_string(),
                item_job: None,
                item_scheme: None,
                item_port: None,
                item_metrics_path: None,
                item_enabled: true,
                item_sort_order: 0,
                exporter_labels: HashMap::new(),
                item_labels: HashMap::new(),
                source: None,
            }],
        );
        let mut metric_queries = HashMap::new();
        metric_queries.insert(exporter_id, queries);
        HostEnrichmentInputs {
            effective_profiles,
            metric_queries,
            query_source_assignments: Vec::new(),
            metric_set_assignments: Vec::new(),
            metric_set_items: HashMap::new(),
            default_list_items: Vec::new(),
            host_overrides: overrides,
            list_ping_max_age_seconds: None,
        }
    }

    #[test]
    fn exporter_metrics_reach_the_inspector_only_when_flagged() {
        let host_id = Uuid::from_u128(10);
        let exporter_id = Uuid::from_u128(20);
        let overrides = HashMap::new();
        let inputs = inputs_with_queries(
            host_id,
            exporter_id,
            vec![
                MetricQueryRecord {
                    metric_query_id: Uuid::from_u128(1),
                    descriptor: descriptor_with("Listed", "%", Value::Object(Default::default())),
                    show_in_inspector: false,
                },
                MetricQueryRecord {
                    metric_query_id: Uuid::from_u128(2),
                    descriptor: descriptor_with(
                        "Inspected",
                        "%",
                        Value::Object(Default::default()),
                    ),
                    show_in_inspector: true,
                },
            ],
            &overrides,
        );

        let (all, inspector) = exporter_derived_metrics(host_id, &inputs);

        assert_eq!(all.len(), 2, "every exporter query belongs to the list");
        assert_eq!(
            inspector.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![Some(Uuid::from_u128(2))],
            "only the flagged query belongs to the inspector"
        );
    }

    #[test]
    fn multiple_assignments_of_one_exporter_remain_distinct_scrape_targets() {
        let host_id = Uuid::from_u128(10);
        let exporter_id = Uuid::from_u128(20);
        let host = bare_host(host_id);
        let assignments = vec![
            profile_assignment(Uuid::from_u128(1), exporter_id, "10.0.0.1", 9100),
            profile_assignment(Uuid::from_u128(2), exporter_id, "10.0.0.2", 9200),
        ];

        let effective = effective_profiles_by_host(&[host], &assignments);
        let targets = effective[&host_id]
            .iter()
            .map(|assignment| (assignment.target.as_deref(), assignment.item_port))
            .collect::<Vec<_>>();

        assert_eq!(
            targets,
            vec![
                (Some("10.0.0.1"), Some(9100)),
                (Some("10.0.0.2"), Some(9200))
            ],
            "an assignment is a target instance, not an exporter-wide override"
        );
    }

    #[test]
    fn effective_query_sources_keep_scope_precedence_across_compatible_types() {
        let site_id = Uuid::from_u128(100);
        let mut host = bare_host(Uuid::from_u128(10));
        host.site_id = Some(site_id);
        let assignments = vec![
            query_source_assignment(
                Uuid::from_u128(1),
                "central-prometheus",
                "prometheus",
                "global",
                None,
                0,
            ),
            query_source_assignment(
                Uuid::from_u128(2),
                "site-victoriametrics",
                "victoriametrics",
                "site",
                Some(site_id),
                0,
            ),
        ];

        let sources = effective_query_sources(&host, &assignments);

        assert_eq!(sources.len(), 2);
        assert_eq!(
            sources[0].name.as_deref(),
            Some("site-victoriametrics"),
            "the site override must be the first compatible source selected by consumers"
        );
        assert_eq!(sources[1].name.as_deref(), Some("central-prometheus"));
    }

    #[test]
    fn a_host_with_no_exporters_gets_no_metrics_rather_than_someone_elses() {
        let overrides = HashMap::new();
        let inputs = inputs_with_queries(
            Uuid::from_u128(10),
            Uuid::from_u128(20),
            vec![MetricQueryRecord {
                metric_query_id: Uuid::from_u128(1),
                descriptor: descriptor_with("Listed", "%", Value::Object(Default::default())),
                show_in_inspector: true,
            }],
            &overrides,
        );

        // A different host: the exporter map has no entry for it.
        let (all, inspector) = exporter_derived_metrics(Uuid::from_u128(11), &inputs);

        assert!(
            all.is_empty() && inspector.is_empty(),
            "metrics must not leak from a host that happens to be in the same batch"
        );
    }

    #[test]
    fn the_default_list_fallback_only_adds_and_never_replaces() {
        let host_id = Uuid::from_u128(10);
        let overrides = HashMap::new();
        let mut inputs = inputs_with_queries(host_id, Uuid::from_u128(20), Vec::new(), &overrides);
        inputs.default_list_items = vec![MetricSetItem {
            metric_query_id: Uuid::from_u128(1),
            descriptor: descriptor_with("Fallback", "%", Value::Object(Default::default())),
            show_in_inspector: true,
            exporter_id: Some(Uuid::from_u128(20)),
        }];

        let host = bare_host(host_id);
        let mut all = vec![(
            Some(Uuid::from_u128(99)),
            descriptor_with("FromExporter", "%", Value::Object(Default::default())),
        )];
        let mut inspector = vec![(
            Some(Uuid::from_u128(99)),
            descriptor_with("FromExporter", "%", Value::Object(Default::default())),
        )];

        // No metric set assigned, and the descriptor carries no query source
        // requirement, so the fallback applies.
        apply_metric_sets_or_exporter_defaults(&host, &inputs, &[], &mut all, &mut inspector);

        assert_eq!(
            inspector.len(),
            1,
            "the fallback must not clear the inspector list — only an explicit \
             metric set replaces it"
        );
        assert!(
            all.iter().any(|(id, _)| *id == Some(Uuid::from_u128(99))),
            "the fallback must not drop what the exporters already produced"
        );
    }

    #[test]
    fn apply_host_overrides_replaces_label_unit_and_display() {
        let host_id = Uuid::new_v4();
        let mq_id = Uuid::new_v4();
        let mut overrides = HashMap::new();
        overrides.insert(
            (host_id, mq_id),
            HostOverrideResolved {
                label_override: Some("Host CPU".to_string()),
                unit_override: Some("ms".to_string()),
                options_override: Some(serde_json::json!({
                    "status": {"mode": "numeric", "warning": 50, "critical": 90}
                })),
            },
        );
        let mut descriptors = vec![(
            Some(mq_id),
            descriptor_with(
                "Default label",
                "%",
                serde_json::json!({"display": {"status": {"mode": "state"}}}),
            ),
        )];
        apply_host_overrides(&overrides, host_id, &mut descriptors);
        let (_, descriptor) = &descriptors[0];
        assert_eq!(descriptor.label.as_deref(), Some("Host CPU"));
        assert_eq!(descriptor.unit.as_deref(), Some("ms"));
        let display = descriptor.options.get("display").unwrap();
        let mode = display.get("status").and_then(|s| s.get("mode")).unwrap();
        assert_eq!(mode.as_str(), Some("numeric"));
    }

    #[test]
    fn apply_host_overrides_skips_descriptors_without_metric_query_id() {
        let host_id = Uuid::new_v4();
        let mq_id = Uuid::new_v4();
        let mut overrides = HashMap::new();
        overrides.insert(
            (host_id, mq_id),
            HostOverrideResolved {
                label_override: Some("Should not apply".to_string()),
                unit_override: None,
                options_override: None,
            },
        );
        let mut descriptors = vec![(None, descriptor_with("Untouched", "%", Value::Null))];
        apply_host_overrides(&overrides, host_id, &mut descriptors);
        let (_, descriptor) = &descriptors[0];
        assert_eq!(descriptor.label.as_deref(), Some("Untouched"));
    }

    #[test]
    fn apply_host_overrides_does_not_apply_other_hosts_overrides() {
        let host_a = Uuid::new_v4();
        let host_b = Uuid::new_v4();
        let mq_id = Uuid::new_v4();
        let mut overrides = HashMap::new();
        overrides.insert(
            (host_b, mq_id),
            HostOverrideResolved {
                label_override: Some("Host B label".to_string()),
                unit_override: None,
                options_override: None,
            },
        );
        let mut descriptors = vec![(
            Some(mq_id),
            descriptor_with("Host A label", "%", Value::Null),
        )];
        apply_host_overrides(&overrides, host_a, &mut descriptors);
        let (_, descriptor) = &descriptors[0];
        assert_eq!(descriptor.label.as_deref(), Some("Host A label"));
    }

    #[test]
    fn rule_sources_match_through_the_typed_predicate() {
        let mut host = bare_host(Uuid::from_u128(77));
        let mut rule_row = profile_assignment(Uuid::from_u128(1), Uuid::from_u128(2), "h", 9100);
        rule_row.scope_type = "rule".to_string();
        rule_row.scope_id = Some(Uuid::from_u128(5));
        assert!(
            !profile_assignment_matches_host(&host, &rule_row),
            "the internal rule scope is not a manual scope and must not match by scope_id"
        );

        rule_row.source = Some(Box::new(crate::domain::RuleSource {
            rule_id: Uuid::from_u128(5),
            match_: crate::domain::TargetRuleMatch::parse(
                &serde_json::json!({"kind": ["device"], "status": ["active"]}),
            )
            .expect("rule match"),
        }));
        assert!(
            !profile_assignment_matches_host(&host, &rule_row),
            "a host without status must not match an active-only rule"
        );
        host.status = Some("active".to_string());
        assert!(profile_assignment_matches_host(&host, &rule_row));

        // The manual path is unchanged: a global row matches, a site row needs
        // the host's site.
        let manual = profile_assignment(Uuid::from_u128(3), Uuid::from_u128(4), "m", 9100);
        assert!(profile_assignment_matches_host(&host, &manual));
        let mut site_scoped = manual;
        site_scoped.scope_type = "site".to_string();
        site_scoped.scope_id = Some(Uuid::from_u128(9));
        assert!(!profile_assignment_matches_host(&host, &site_scoped));
    }

    #[test]
    fn golden_mode_priority_exclude_override_and_tie_breaker() {
        let host_id = Uuid::from_u128(100);
        let role_id = Uuid::from_u128(200);
        let site_id = Uuid::from_u128(300);
        let node_exporter = Uuid::from_u128(1000);
        let nginx_exporter = Uuid::from_u128(2000);

        let mut host = bare_host(host_id);
        host.role_id = Some(role_id);
        host.site_id = Some(site_id);

        // 1. Global node baseline + role nginx include.
        let global_node =
            profile_assignment(Uuid::from_u128(1), node_exporter, "global-node", 9100);
        let mut role_nginx =
            profile_assignment(Uuid::from_u128(2), nginx_exporter, "role-nginx", 9113);
        role_nginx.scope_type = "role".to_string();
        role_nginx.scope_id = Some(role_id);
        role_nginx.exporter_slug = "nginx".to_string();
        role_nginx.default_job = "nginx".to_string();

        // All-include produces both targets (legacy equivalence).
        let (all_inc, _) = resolve_profile_assignments_explained(
            &host,
            &[global_node.clone(), role_nginx.clone()],
        );
        assert_eq!(all_inc.len(), 2);

        // 2. Host override on node replaces port 9100 -> 9200 without duplicating target.
        let mut host_override = profile_assignment(
            Uuid::from_u128(3),
            node_exporter,
            "host-node-override",
            9200,
        );
        host_override.scope_type = "device".to_string();
        host_override.scope_id = Some(host_id);
        host_override.mode = "override".to_string();
        let (with_override, decisions) = resolve_profile_assignments_explained(
            &host,
            &[
                global_node.clone(),
                role_nginx.clone(),
                host_override.clone(),
            ],
        );
        assert_eq!(
            with_override.len(),
            2,
            "override must not create a duplicate target"
        );
        let node_eff = with_override
            .iter()
            .find(|a| a.exporter_id == node_exporter)
            .unwrap();
        assert_eq!(node_eff.item_port, Some(9200));
        let node_dec = decisions
            .iter()
            .find(|d| d.exporter_id == node_exporter)
            .unwrap();
        assert_eq!(node_dec.effective_mode, "override");
        assert_eq!(node_dec.winning_assignment_id, host_override.id);
        assert!(node_dec.overridden_fields.contains(&"port".to_string()));

        // 3. Host exclude on node removes ONLY node, leaving role nginx untouched.
        let mut host_exclude =
            profile_assignment(Uuid::from_u128(4), node_exporter, "host-node-exclude", 9100);
        host_exclude.scope_type = "device".to_string();
        host_exclude.scope_id = Some(host_id);
        host_exclude.mode = "exclude".to_string();
        let (with_exclude, ex_decisions) = resolve_profile_assignments_explained(
            &host,
            &[
                global_node.clone(),
                role_nginx.clone(),
                host_exclude.clone(),
            ],
        );
        assert_eq!(with_exclude.len(), 1);
        assert_eq!(with_exclude[0].exporter_id, nginx_exporter);
        let ex_dec = ex_decisions
            .iter()
            .find(|d| d.exporter_id == node_exporter)
            .unwrap();
        assert_eq!(ex_dec.effective_mode, "exclude");
        assert!(!ex_dec.emitted);

        // 4. Different jobs of the same exporter stay independent.
        let mut node_alt_job =
            profile_assignment(Uuid::from_u128(5), node_exporter, "node-alt", 9101);
        node_alt_job.item_job = Some("node_custom".to_string());
        let (diff_jobs, _) = resolve_profile_assignments_explained(
            &host,
            &[
                global_node.clone(),
                host_exclude.clone(),
                node_alt_job.clone(),
            ],
        );
        assert_eq!(diff_jobs.len(), 1);
        assert_eq!(diff_jobs[0].effective_job(), "node_custom");

        // 5. Equal scope + equal priority deterministic tie-breaker:
        //    exclude > override > include, and lower UUID wins at equal mode/priority.
        let mut ov_a = profile_assignment(Uuid::from_u128(10), node_exporter, "ov-a", 9301);
        ov_a.scope_type = "site".to_string();
        ov_a.scope_id = Some(site_id);
        ov_a.mode = "override".to_string();
        ov_a.priority = 50;
        let mut ov_b = profile_assignment(Uuid::from_u128(20), node_exporter, "ov-b", 9302);
        ov_b.scope_type = "site".to_string();
        ov_b.scope_id = Some(site_id);
        ov_b.mode = "override".to_string();
        ov_b.priority = 50;
        let (tie_res, tie_dec) = resolve_profile_assignments_explained(
            &host,
            &[ov_b.clone(), ov_a.clone(), global_node],
        );
        assert_eq!(tie_res.len(), 1);
        assert_eq!(tie_res[0].id, ov_a.id);
        assert_eq!(tie_res[0].item_port, Some(9301));
        assert_eq!(tie_dec[0].winning_assignment_id, ov_a.id);
    }
}
