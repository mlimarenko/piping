//! The monitoring host read model: a discovered host enriched with its
//! resolved scrape/metric/query-source configuration, plus the descriptor
//! accessors shared by the poller, the provider clients, and the REST layer.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use piping_inventory_domain::inventory::domain::{
    DiscoveryInterfaceAddress, DiscoveryIpAddress, DiscoveryServiceIdentity,
};

#[derive(Debug, Clone, Default)]
pub struct HostMonitoringConfig {
    pub scrapes: Vec<MonitoringScrapeConfig>,
    pub metrics: Vec<MonitoringMetricDescriptor>,
    pub inspector_metrics: Vec<MonitoringMetricDescriptor>,
    pub query_sources: Vec<MonitoringQuerySourceConfig>,
    /// Persistent Piping-managed bindings keyed by their monitoring source.
    /// A managed host is addressed by the stored Zabbix hostid, never by a
    /// name; retired and pending bindings fail closed for reads.
    pub managed_bindings: Vec<ManagedHostBinding>,
    /// Opt-in native ping availability descriptor.
    ///
    /// Internal to the list pipeline: it is not a stored metric and never joins
    /// `metrics` or `inspector_metrics`, so discovery, latest-value and live
    /// metric consumers cannot see it as a normal query.
    pub list_ping: Option<MonitoringMetricDescriptor>,
}

impl HostMonitoringConfig {
    pub(crate) fn configured_list_metrics(
        &self,
    ) -> impl Iterator<Item = &MonitoringMetricDescriptor> {
        self.metrics
            .iter()
            .filter(|descriptor| descriptor.show_in_list)
    }

    /// Configured metrics in display order, followed by the list-only ping.
    pub fn list_metrics(&self) -> impl Iterator<Item = &MonitoringMetricDescriptor> {
        self.configured_list_metrics().chain(self.list_ping.iter())
    }
}

/// One durable Piping ownership binding for this inventory object and source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedHostBinding {
    pub query_source_id: Uuid,
    pub binding_id: Uuid,
    pub zabbix_hostid: Option<String>,
    pub state: String,
    pub retired: bool,
}

#[derive(Debug, Clone, Default, Serialize, utoipa::ToSchema)]
pub struct MonitoringScrapeConfig {
    pub name: Option<String>,
    pub enabled: Option<bool>,
    pub target: Option<String>,
    pub target_source: Option<String>,
    pub job: Option<String>,
    pub scheme: Option<String>,
    pub metrics_path: Option<String>,
    /// Metrics port this scrape declares: the profile item's explicit `port`,
    /// else the exporter's declared `default_port`. Never a listener port, and
    /// never a request-level or configured host default.
    pub port: Option<u16>,
    pub labels: HashMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, utoipa::ToSchema)]
pub struct MonitoringMetricDescriptor {
    pub name: String,
    pub label: Option<String>,
    pub query: String,
    pub unit: Option<String>,
    pub value_type: Option<String>,
    pub widget_type: Option<String>,
    pub description: Option<String>,
    pub source_type: Option<String>,
    pub query_type: Option<String>,
    pub options: Value,
    /// Whether this metric should surface as an inline list/table label.
    ///
    /// Resolved as the set-item `show_in_list` override OR the metric-level
    /// `default_show_in_list`, mirroring how `show_in_inspector` resolves.
    pub show_in_list: bool,
    /// Inline list render hint (`auto`, `dot`, `value`, `boolean`, `gauge`).
    pub list_render: String,
    /// Identity of the stored metric query this descriptor came from; absent
    /// for descriptors with no stored query (for example the one-shot
    /// live-test path). Per-host overrides address this id, so two queries that
    /// share the same `query` text stay distinct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric_query_id: Option<Uuid>,
    /// Optional visual grouping for inspector metric rendering. `null` means
    /// "uncategorized". Set from the metric query's `category`; not a free-form
    /// label override.
    pub category: Option<String>,
    /// Optional machine-readable meaning for cross-surface rendering. `availability`
    /// marks the canonical host up/down metric selected by backend scope rules.
    pub semantic: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct MonitoringQuerySourceConfig {
    pub query_source_id: Option<Uuid>,
    pub name: Option<String>,
    pub source_type: String,
    pub query_url: Option<String>,
    /// Canonical named-secret identity for a monitoring source. This is
    /// populated from `secret_usage_binding`; a source never persists a second
    /// credential reference of its own, for either query or alert sources.
    pub credential_secret_id: Option<Uuid>,
    pub timeout_ms: Option<u64>,
    pub options: Value,
}

#[derive(Debug, Clone)]
pub struct DiscoveryHost {
    pub host_id: Uuid,
    pub host_name: String,
    /// Base address of the discovery target. Empty for a `service` candidate
    /// with no usable address; such a candidate stays in the scan so coverage
    /// can explain it, and the render path never emits it as a target.
    pub host_address: String,
    pub kind: String,
    /// Service identity of a `service` row: its declared parent and the
    /// provenance of the row's address. `None` for device and virtual-machine
    /// rows. `host_id` above stays the service's OWN id — this struct is the
    /// only place the parent is named, so a service id is never read as a host
    /// observability id (host-bound consumers read the host-only view).
    pub service: Option<DiscoveryServiceIdentity>,
    /// Typed facts of an `ip_address` row: its own UUID (already `host_id`),
    /// its CIDR/address family, own DNS name, own VRF and its assigned object.
    /// `None` for every other kind. The row is its own monitoring target, so
    /// consumers read its address and tenant here instead of inventing them
    /// from the assigned parent.
    pub ip_address: Option<DiscoveryIpAddress>,
    pub site_id: Option<Uuid>,
    pub site_name: Option<String>,
    pub site_slug: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub tenant_name: Option<String>,
    pub tenant_slug: Option<String>,
    pub role_id: Option<Uuid>,
    pub role_name: Option<String>,
    pub role_slug: Option<String>,
    pub status: Option<String>,
    pub platform_name: Option<String>,
    /// Typed platform identity (`dcim_platform`), the value a target rule's
    /// `platform` predicate compares. `platform_name` stays display-only.
    pub platform_id: Option<Uuid>,
    pub model: Option<String>,
    pub manufacturer: Option<String>,
    pub serial: Option<String>,
    pub asset_tag: Option<String>,
    pub primary_ip4: Option<String>,
    pub primary_ip6: Option<String>,
    pub interfaces: Option<String>,
    pub interface_addresses: Vec<DiscoveryInterfaceAddress>,
    pub tunnel_addresses: Vec<DiscoveryInterfaceAddress>,
    pub contacts: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub site_facility: Option<String>,
    pub site_address: Option<String>,
    pub site_region: Option<String>,
    pub site_group: Option<String>,
    pub tenant_group: Option<String>,
    pub rack: Option<String>,
    pub cluster: Option<String>,
    /// Canonical tag membership (`text[]` of canonical UUID strings) loaded with
    /// the host row in one batch. It carries the synced membership as stored;
    /// it is a matching fact, never a scrape label or response field.
    pub tags: Vec<String>,
    pub monitoring: HostMonitoringConfig,
}

pub fn descriptor_source_type(descriptor: &MonitoringMetricDescriptor) -> &str {
    descriptor
        .source_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("prometheus")
}

pub fn descriptor_query_type(descriptor: &MonitoringMetricDescriptor) -> &str {
    descriptor
        .query_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            if is_zabbix_source_type(descriptor_source_type(descriptor)) {
                "zabbix_item_key"
            } else {
                "promql"
            }
        })
}

pub fn is_zabbix_source_type(source_type: &str) -> bool {
    source_type.eq_ignore_ascii_case("zabbix")
}

pub fn is_prometheus_compatible_source_type(source_type: &str) -> bool {
    matches!(
        source_type.to_ascii_lowercase().as_str(),
        "prometheus" | "victoriametrics"
    )
}

pub fn source_type_matches_descriptor(source_type: &str, descriptor_source_type: &str) -> bool {
    source_type.eq_ignore_ascii_case(descriptor_source_type)
        || (is_prometheus_compatible_source_type(source_type)
            && is_prometheus_compatible_source_type(descriptor_source_type))
}

/// Descriptor option carrying the native list-ping maximum sample age.
///
/// The synthetic list availability descriptor is id-less, so this marker is
/// part of its identity: an ordinary registered query with the same text can
/// never share its group or cache identity.
pub const NATIVE_PING_MAX_AGE_OPTION: &str = "native_ping_max_age_seconds";

/// Read and bound a native list-ping maximum age from descriptor options.
///
/// A value outside the validated `1..=300` range is ignored, so a stale cached
/// payload cannot widen the trusted window.
pub fn native_ping_max_age_from_options(options: &Value) -> Option<u64> {
    options
        .get(NATIVE_PING_MAX_AGE_OPTION)
        .and_then(Value::as_u64)
        .filter(|seconds| {
            (1..=piping_inventory_domain::config::MAX_MONITORING_LIST_PING_MAX_AGE_SECONDS)
                .contains(seconds)
        })
}

/// The native-ping marker, only on the synthetic id-less descriptor.
///
/// A persisted descriptor with a `metric_query_id` keeps the ordinary scrape
/// path even if its stored options happen to contain the key.
pub fn descriptor_native_ping_max_age_seconds(
    descriptor: &MonitoringMetricDescriptor,
) -> Option<u64> {
    descriptor
        .metric_query_id
        .is_none()
        .then(|| native_ping_max_age_from_options(&descriptor.options))
        .flatten()
}

/// The opaque source binding carried by a synthetic native ping descriptor.
pub fn descriptor_native_ping_source_key(descriptor: &MonitoringMetricDescriptor) -> Option<&str> {
    descriptor
        .options
        .get("native_ping_source_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
}

/// Opaque identity of the persisted source a native ping descriptor is bound
/// to.
///
/// A source reassignment changes this key, so a previously cached clocked
/// sample cannot be read as belonging to the new source. The hash covers the
/// source id, its effective query URL and its correlation options; no raw URL
/// or credential leaves the backend.
#[must_use]
pub fn native_ping_source_key(source: &MonitoringQuerySourceConfig) -> Option<String> {
    use sha2::{Digest, Sha256};

    let query_source_id = source.query_source_id?;
    let query_url = source
        .query_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())?;
    let correlation = source
        .options
        .get("correlation")
        .cloned()
        .unwrap_or(Value::Null);
    let identity = serde_json::json!({
        "query_source_id": query_source_id,
        "query_url": query_url,
        "correlation": correlation,
    });
    let bytes = serde_json::to_vec(&identity).ok()?;
    Some(hex::encode(Sha256::digest(bytes)))
}

/// Build the synthetic, list-only availability descriptor for an opted-in
/// instance.
///
/// It has no `metric_query_id`: it is not a stored catalogue metric, so it
/// cannot be selected by an applied profile, metric set or host override. The
/// `options` marker carries the maximum sample age into the poller and the
/// cache payload; `native_ping_source_key` is present only when a persisted
/// source qualified, and the poller fetches nothing without it.
pub fn native_ping_availability_descriptor(
    max_age_seconds: u64,
    source: Option<&MonitoringQuerySourceConfig>,
) -> MonitoringMetricDescriptor {
    let mut options = serde_json::Map::new();
    options.insert(
        NATIVE_PING_MAX_AGE_OPTION.to_string(),
        serde_json::json!(max_age_seconds),
    );
    // A descriptor without a bound source is still emitted so the browser can
    // see the marker and render gray. It just has no source key, and the
    // poller will not group or fetch it.
    if let Some(source_key) = source.and_then(native_ping_source_key) {
        options.insert(
            "native_ping_source_key".to_string(),
            Value::String(source_key),
        );
    }
    MonitoringMetricDescriptor {
        // `name` and `label` are identical on purpose: a descriptor without a
        // stored id is keyed by `name` in the browser, while the cache
        // reconstructs that name from `label`.
        name: "Ping".to_string(),
        label: Some("Ping".to_string()),
        query: format!("ping_loss_ratio[{max_age_seconds}s]"),
        unit: None,
        value_type: Some("state".to_string()),
        widget_type: Some("badge".to_string()),
        description: Some("Native ping reply inside the configured maximum sample age".to_string()),
        source_type: Some(
            source
                .map(|source| source.source_type.clone())
                .unwrap_or_else(|| "prometheus".to_string()),
        ),
        query_type: Some("promql".to_string()),
        options: Value::Object(options),
        show_in_list: true,
        list_render: "boolean".to_string(),
        metric_query_id: None,
        category: None,
        semantic: Some("availability".to_string()),
    }
}

pub fn metric_descriptor_has_query_source(
    descriptor: &MonitoringMetricDescriptor,
    sources: &[MonitoringQuerySourceConfig],
) -> bool {
    let descriptor_source_type = descriptor_source_type(descriptor);
    sources
        .iter()
        .any(|source| source_type_matches_descriptor(&source.source_type, descriptor_source_type))
}

/// One selectable Zabbix item for a managed host. The catalog never carries
/// current values or secret material; `value_type` is the raw Zabbix type code.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct ZabbixMetricItem {
    pub itemid: String,
    pub name: String,
    pub key: String,
    pub units: String,
    pub value_type: String,
}

/// Bounded host-scoped item catalog used by the metric selector.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct ZabbixMetricItemCatalog {
    pub items: Vec<ZabbixMetricItem>,
    pub has_more: bool,
}

/// Deterministic host fixture shared by the monitoring context unit tests.
#[cfg(test)]
pub(crate) fn sample_host() -> DiscoveryHost {
    DiscoveryHost {
        host_id: Uuid::nil(),
        host_name: "db-01".to_string(),
        host_address: "10.0.0.10".to_string(),
        kind: "virtual_machine".to_string(),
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
        status: Some("active".to_string()),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_type_matching_allows_prometheus_compatible_sources() {
        assert!(source_type_matches_descriptor(
            "victoriametrics",
            "prometheus"
        ));
        assert!(source_type_matches_descriptor(
            "prometheus",
            "victoriametrics"
        ));
        assert!(source_type_matches_descriptor("zabbix", "zabbix"));
        assert!(!source_type_matches_descriptor("zabbix", "prometheus"));
    }

    #[test]
    fn native_ping_marker_is_ignored_on_a_persisted_descriptor() {
        let mut descriptor = MonitoringMetricDescriptor {
            query: "ping_loss_ratio[120s]".to_string(),
            options: serde_json::json!({ NATIVE_PING_MAX_AGE_OPTION: 120 }),
            ..MonitoringMetricDescriptor::default()
        };
        assert_eq!(
            descriptor_native_ping_max_age_seconds(&descriptor),
            Some(120)
        );
        descriptor.metric_query_id = Some(Uuid::from_u128(7));
        assert_eq!(
            descriptor_native_ping_max_age_seconds(&descriptor),
            None,
            "a stored metric keeps the ordinary scrape path"
        );
    }

    #[test]
    fn default_metric_fallback_requires_matching_query_source() {
        let prometheus_descriptor = MonitoringMetricDescriptor {
            name: "load1".to_string(),
            query: "node_load1".to_string(),
            source_type: Some("prometheus".to_string()),
            query_type: Some("promql".to_string()),
            options: Value::Object(Default::default()),
            list_render: "auto".to_string(),
            ..MonitoringMetricDescriptor::default()
        };
        let zabbix_descriptor = MonitoringMetricDescriptor {
            name: "zabbix-agent-ping".to_string(),
            label: Some("Agent ping".to_string()),
            query: "agent.ping".to_string(),
            unit: None,
            value_type: Some("state".to_string()),
            widget_type: Some("badge".to_string()),
            description: None,
            source_type: Some("zabbix".to_string()),
            query_type: Some("zabbix_item_key".to_string()),
            options: Value::Object(Default::default()),
            show_in_list: true,
            list_render: "auto".to_string(),
            metric_query_id: None,
            category: None,
            semantic: None,
        };
        let victoria_source = MonitoringQuerySourceConfig {
            source_type: "victoriametrics".to_string(),
            query_url: Some("https://monitoring.example/api/v1/query".to_string()),
            ..MonitoringQuerySourceConfig::default()
        };

        assert!(metric_descriptor_has_query_source(
            &prometheus_descriptor,
            std::slice::from_ref(&victoria_source),
        ));
        assert!(!metric_descriptor_has_query_source(
            &zabbix_descriptor,
            std::slice::from_ref(&victoria_source),
        ));
        assert!(metric_descriptor_has_query_source(
            &zabbix_descriptor,
            &[MonitoringQuerySourceConfig {
                source_type: "zabbix".to_string(),
                query_url: Some("https://zabbix.example/api_jsonrpc.php".to_string()),
                ..MonitoringQuerySourceConfig::default()
            }],
        ));
    }
}
