//! Monitoring domain: host read-model types, provider vocabulary, query
//! templating, fleet-vector correlation, and alert normalization. Pure logic —
//! no I/O.

pub mod alerts;
pub mod correlation;
pub mod exporter_discovery;
pub mod host;
pub mod provisioning;
pub mod source;
pub mod target_rule;
pub mod templating;

pub use alerts::{
    AlertProvider, HostAlert, alert_provider_for_source_type, alert_provider_query_url,
    correlate_alerts_by_host, parse_alerts_for_provider,
};
pub use correlation::{
    build_host_correlation_index, correlation_label_for_source, correlation_match_for_source,
    demux_vector_by_host_label, is_list_capable_query, scope_prometheus_metric_to_host,
};
pub use exporter_discovery::{
    DiscoveryGroup, DiscoveryPlatform, DiscoveryProof, DiscoveryReport, DiscoverySource,
    DiscoveryStatus, EXPORTER_SIGNATURES, EndpointIdentity, EndpointObservation, ExporterSignature,
    IdentifierKind, ObservationProvenance, is_valid_reason_code, normalize_discovery_path,
    normalize_machine_identifier, reason, resolve_exporter_type,
};
pub use host::{
    DiscoveryHost, HostMonitoringConfig, ManagedHostBinding, MonitoringMetricDescriptor,
    MonitoringQuerySourceConfig, MonitoringScrapeConfig, ZabbixMetricItem, ZabbixMetricItemCatalog,
    descriptor_query_type, descriptor_source_type, is_prometheus_compatible_source_type,
    is_zabbix_source_type, metric_descriptor_has_query_source, source_type_matches_descriptor,
};
pub use source::{LatestMetricSourceInfo, PinnedMonitoringResolution, ResolvedMetricQuerySource};
pub use target_rule::{
    MONITORING_TARGET_RULE_SOURCE_MAX, RuleSource, TargetRuleKind, TargetRuleMatch,
};
pub use templating::{render_host_metric_query, render_zabbix_host_selector};
