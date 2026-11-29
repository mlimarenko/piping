//! Exporter discovery run ingestion: resolve one host's collected evidence and
//! its endpoint probes into the contract report.
//!
//! The monitoring owner is the only writer of this report. It never trusts the
//! payload: the run binding is checked by the caller, declared endpoints come
//! from the host's current monitoring configuration, and probe targets stay
//! inside the host's own addresses. Service-discovery changes are not made here.

use std::collections::BTreeMap;

use crate::domain::exporter_discovery::{
    ConnectProof, DiscoveryReport, DiscoveryStatus, EndpointIdentity, ObservationProvenance, reason,
};
use crate::domain::host::DiscoveryHost;
use piping_inventory_domain::errors::AppError;

use super::exporter_discovery::{
    DeclaredEndpoint, DiscoveryCollectionArtifact, ExtraEndpoint, HostEvidence, probe_observation,
    resolve_host_inspection,
};
use super::exporter_probe::{ProbeSettings, ProbeTarget, probe_targets};

/// Fully bound input for one host's discovery ingestion.
pub struct DiscoveryIngestInput {
    pub collection: DiscoveryCollectionArtifact,
    pub host: DiscoveryHost,
    pub admission: DiscoveryProbeAdmission,
}

/// Extra endpoint authority copied from the persisted launch, not the callback.
pub struct DiscoveryProbeAdmission {
    pub approved_extra_endpoints: Vec<ExtraEndpoint>,
}

pub struct DiscoveryIngestResult {
    pub report: DiscoveryReport,
    pub probe_target_count: usize,
}

/// Resolve the report for one host. Pure read: no database write and no
/// service-discovery mutation.
pub async fn ingest_discovery_run(
    input: DiscoveryIngestInput,
    probe_settings: ProbeSettings,
) -> Result<DiscoveryIngestResult, AppError> {
    let collection = &input.collection;
    collection.validate()?;
    let host = &input.host;
    if host.host_id != collection.host_id {
        return Err(AppError::Validation(
            "discovery collection host does not match the loaded host".to_string(),
        ));
    }
    if host.kind != collection.source_kind {
        return Err(AppError::Validation(
            "discovery collection source kind does not match the host".to_string(),
        ));
    }
    let observable_addresses = observable_addresses(host);
    let excluded = collection.options.excluded_hosts.iter().any(|value| {
        value == &host.host_name
            || value == &host.host_id.to_string()
            || observable_addresses.iter().any(|address| address == value)
    });
    let whole_host_skipped = excluded || collection.skipped;
    let evidence = if whole_host_skipped || !collection.sources.host_inspection {
        HostEvidence::skipped(collection.platform())
    } else {
        HostEvidence::parse(collection)?
    };
    let provenance = ObservationProvenance {
        run_id: collection.run_id,
        run_group_id: collection.run_group_id,
        connection_target_id: collection.connection_target_id,
        source_kind: collection.source_kind.clone(),
        source_id: collection.host_id,
        observed_from: "runner".to_string(),
    };
    let declared = declared_endpoints(host);
    let observed_at = collection.finished_at.clone();
    let resolution = resolve_host_inspection(
        &evidence,
        &declared,
        &observable_addresses,
        &collection.options.excluded_ports,
        &provenance,
        &observed_at,
        collection.options.detect_exporter_type,
        collection.options.max_endpoints_per_host,
    );

    let mut observations = resolution.observations;
    let mut probe_target_count = 0;
    if collection.sources.endpoint_probe && !whole_host_skipped {
        let probe_provenance = ObservationProvenance {
            observed_from: "backend".to_string(),
            ..provenance.clone()
        };
        let (targets, denied) =
            probe_targets_for_run(host, &declared, collection, &input.admission)?;
        for endpoint in denied {
            observations.push(probe_observation(
                &endpoint,
                &probe_provenance,
                &observed_at,
                DiscoveryStatus::Skipped,
                reason::OUT_OF_SCOPE,
                ConnectProof {
                    connected: false,
                    http_status: None,
                    content_type: None,
                    body_size: None,
                    redirect: None,
                    tls_verified: None,
                    duration_ms: 0,
                },
                None,
                collection.options.labels.clone(),
            ));
        }
        probe_target_count = targets.len();
        if !targets.is_empty() {
            let probes = probe_targets(
                targets,
                &probe_provenance,
                &observed_at,
                probe_settings,
                collection.options.probe_concurrency,
            )
            .await;
            observations.extend(probes);
        }
    }

    let mut host_names = BTreeMap::new();
    host_names.insert(host.host_id, (host.host_name.clone(), host.kind.clone()));
    let sources = BTreeMap::from([
        (
            "host_inspection".to_string(),
            collection.sources.host_inspection,
        ),
        (
            "endpoint_probe".to_string(),
            collection.sources.endpoint_probe,
        ),
    ]);
    let report = DiscoveryReport::build(
        collection.run_id,
        collection.run_group_id,
        collection.started_at.clone(),
        collection.finished_at.clone(),
        sources,
        &host_names,
        observations,
    );
    report.validate()?;
    Ok(DiscoveryIngestResult {
        report,
        probe_target_count,
    })
}

/// Addresses the host can legitimately be scraped at. Display names never
/// qualify.
#[must_use]
pub fn observable_addresses(host: &DiscoveryHost) -> Vec<String> {
    let mut addresses = Vec::new();
    let mut push = |value: &str| {
        let value = value.trim();
        if !value.is_empty() && !addresses.iter().any(|existing| existing == value) {
            addresses.push(value.to_string());
        }
    };
    push(&host.host_address);
    if let Some(value) = host.primary_ip4.as_deref() {
        push(value);
    }
    if let Some(value) = host.primary_ip6.as_deref() {
        push(value);
    }
    for item in host
        .interface_addresses
        .iter()
        .chain(host.tunnel_addresses.iter())
    {
        push(&item.address);
    }
    addresses
}

/// Declared endpoints from the host's current monitoring assignments.
#[must_use]
pub fn declared_endpoints(host: &DiscoveryHost) -> Vec<DeclaredEndpoint> {
    let observable = observable_addresses(host);
    let fallback_address = observable.first().cloned().unwrap_or_default();
    host.monitoring
        .scrapes
        .iter()
        .filter(|scrape| scrape.enabled != Some(false))
        .filter_map(|scrape| {
            let port = scrape.port?;
            let address = scrape
                .target
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(fallback_address.as_str())
                .to_string();
            let scheme = scrape
                .scheme
                .as_deref()
                .map(str::to_ascii_lowercase)
                .unwrap_or_else(|| "http".to_string());
            let path = scrape
                .metrics_path
                .as_deref()
                .map(super::super::domain::exporter_discovery::normalize_discovery_path)
                .unwrap_or_else(|| "/metrics".to_string());
            let endpoint =
                EndpointIdentity::validated(host.host_id, &address, port, &scheme, &path).ok()?;
            Some(DeclaredEndpoint {
                endpoint,
                exporter_type: None,
                labels: scrape
                    .labels
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            })
        })
        .collect()
}

fn probe_targets_for_run(
    host: &DiscoveryHost,
    declared: &[DeclaredEndpoint],
    collection: &DiscoveryCollectionArtifact,
    admission: &DiscoveryProbeAdmission,
) -> Result<(Vec<ProbeTarget>, Vec<EndpointIdentity>), AppError> {
    let observable = observable_addresses(host);
    let approved = admission
        .approved_extra_endpoints
        .iter()
        .map(|extra| {
            EndpointIdentity::validated(
                host.host_id,
                &extra.host,
                extra.port,
                &extra.scheme,
                &extra.path,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut targets = Vec::new();
    let mut denied = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let cap = collection.options.max_endpoints_per_host;
    for declared_endpoint in declared {
        let endpoint = &declared_endpoint.endpoint;
        if targets.len() >= cap {
            break;
        }
        if collection.options.excluded_ports.contains(&endpoint.port)
            || !seen.insert(endpoint.sort_key())
        {
            continue;
        }
        targets.push(ProbeTarget {
            endpoint: endpoint.clone(),
            exporter_type: declared_endpoint.exporter_type.clone(),
            labels: declared_endpoint.labels.clone(),
        });
    }
    for extra in &collection.options.extra_endpoints {
        if targets.len() + denied.len() >= cap {
            break;
        }
        let address = extra.host.trim();
        let endpoint = EndpointIdentity::validated(
            host.host_id,
            address,
            extra.port,
            &extra.scheme,
            &extra.path,
        )?;
        if !approved.contains(&endpoint)
            || !observable.iter().any(|candidate| candidate == address)
            || collection.options.excluded_ports.contains(&extra.port)
        {
            denied.push(endpoint);
            continue;
        }
        if seen.insert(endpoint.sort_key()) {
            targets.push(ProbeTarget {
                endpoint,
                exporter_type: None,
                labels: collection.options.labels.clone(),
            });
        }
    }
    Ok((targets, denied))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::host::sample_host;
    use serde_json::json;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn collection_for(host: &DiscoveryHost, port: u16) -> DiscoveryCollectionArtifact {
        serde_json::from_value(json!({
            "schema_version": 1,
            "run_id": uuid::Uuid::from_u128(1),
            "run_group_id": uuid::Uuid::from_u128(2),
            "connection_target_id": uuid::Uuid::from_u128(3),
            "host_id": host.host_id,
            "host_name": host.host_name,
            "source_kind": host.kind,
            "platform": "linux",
            "started_at": "2026-11-10T00:00:00Z",
            "finished_at": "2026-11-10T00:00:01Z",
            "sources": {"host_inspection": true, "endpoint_probe": true},
            "coverage": {"listeners":"complete", "services":"complete", "processes":"complete", "containers":"not_installed", "listener_owners":"complete"},
            "raw": {"listeners": format!("tcp LISTEN 0 4096 0.0.0.0:{port} 0.0.0.0:* users:((\"node_exporter\",pid=1,fd=3))"), "services":"", "processes":"", "containers":""}
        })).unwrap()
    }

    #[tokio::test]
    async fn curated_report_drops_incidental_machine_text_on_both_platforms() {
        for platform in ["linux", "windows"] {
            for recognized in [false, true] {
                for detect in [false, true] {
                    let mut host = sample_host();
                    host.host_id = uuid::Uuid::from_u128(4);
                    host.host_address = "192.0.2.10".into();
                    host.monitoring.scrapes = [9100, 9200]
                        .into_iter()
                        .map(|port| {
                            crate::domain::host::MonitoringScrapeConfig {
                                enabled: Some(true),
                                port: Some(port),
                                labels: [("team".to_string(), "public-metrics".to_string())]
                                    .into_iter()
                                    .collect(),
                                ..Default::default()
                            }
                        })
                        .collect();
                    let mut collection = collection_for(&host, 9100);
                    collection.platform = platform.into();
                    collection.sources.endpoint_probe = false;
                    collection.options.detect_exporter_type = detect;
                    collection.coverage.listeners = "partial".into();
                    let name = if recognized {
                        "node_exporter"
                    } else {
                        "unknown --token=synthetic-argv-secret"
                    };
                    collection.raw = if platform == "linux" {
                        json!({
                            "listeners": format!("tcp LISTEN 0 128 0.0.0.0:9100 0.0.0.0:* users:((\"{name}\",pid=1,fd=3))"),
                            "processes": "node_exporter --token=synthetic-argv-secret",
                            "services": "node_exporter.service", "containers": "",
                            "environment": "synthetic-environment-secret",
                            "private_key": "synthetic-private-key"
                        })
                    } else {
                        let name = if recognized { "windows_exporter" } else { name };
                        json!({
                            "listeners": [{"address":"0.0.0.0", "port":9100, "process_id":1,
                                           "arguments":"synthetic-argv-secret"}],
                            "processes": [{"id":1, "name":name, "CommandLine":"synthetic-argv-secret",
                                           "environment":"synthetic-environment-secret"}],
                            "services": [], "containers": [],
                            "private_key":"synthetic-private-key"
                        })
                    };
                    let result = ingest_discovery_run(
                        DiscoveryIngestInput {
                            collection,
                            host,
                            admission: DiscoveryProbeAdmission {
                                approved_extra_endpoints: vec![],
                            },
                        },
                        ProbeSettings::validated(500).unwrap(),
                    )
                    .await
                    .unwrap();
                    let serialized = serde_json::to_string(&result.report).unwrap();
                    for marker in [
                        "synthetic-argv-secret",
                        "synthetic-environment-secret",
                        "synthetic-private-key",
                    ] {
                        assert!(!serialized.contains(marker));
                    }
                    assert!(serialized.contains("public-metrics"));
                    let present = result
                        .report
                        .endpoints
                        .iter()
                        .find(|item| item.endpoint.port == 9100)
                        .unwrap();
                    assert!(present.proof.listener.is_some());
                    assert_eq!(
                        present.status == DiscoveryStatus::ConfirmedDiscovered,
                        recognized && detect
                    );
                    assert_eq!(present.proof.owner.is_some(), recognized && detect);
                    let missing = result
                        .report
                        .endpoints
                        .iter()
                        .find(|item| item.endpoint.port == 9200)
                        .unwrap();
                    assert_eq!(missing.status, DiscoveryStatus::Error);
                    assert_eq!(missing.reason, reason::PARTIAL_INSPECTION);
                }
            }
        }
    }

    #[tokio::test]
    async fn fabricated_listener_does_not_authorize_probe() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut host = sample_host();
        host.host_id = uuid::Uuid::from_u128(4);
        host.host_address = "127.0.0.1".into();
        let collection = collection_for(&host, port);
        let result = ingest_discovery_run(
            DiscoveryIngestInput {
                collection,
                host,
                admission: DiscoveryProbeAdmission {
                    approved_extra_endpoints: vec![],
                },
            },
            ProbeSettings::validated(500).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(result.probe_target_count, 0);
        assert!(
            result
                .report
                .endpoints
                .iter()
                .any(|item| item.endpoint.port == port)
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn saved_extra_is_probed_once_and_denied_extra_is_reported() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let denied_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let denied_port = denied_listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = socket.read(&mut request).await;
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        });
        let mut host = sample_host();
        host.host_id = uuid::Uuid::from_u128(4);
        host.host_address = "127.0.0.1".into();
        host.monitoring.scrapes = vec![
            crate::domain::host::MonitoringScrapeConfig {
                enabled: Some(true),
                port: Some(port),
                ..Default::default()
            },
        ];
        let mut collection = collection_for(&host, port);
        let approved: ExtraEndpoint =
            serde_json::from_value(json!({"host":"127.0.0.1","port":port})).unwrap();
        let denied: ExtraEndpoint =
            serde_json::from_value(json!({"host":"127.0.0.1","port":denied_port})).unwrap();
        collection.options.extra_endpoints = vec![approved.clone(), denied];
        let result = ingest_discovery_run(
            DiscoveryIngestInput {
                collection,
                host,
                admission: DiscoveryProbeAdmission {
                    approved_extra_endpoints: vec![approved],
                },
            },
            ProbeSettings::validated(500).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(result.probe_target_count, 1);
        assert!(result.report.endpoints.iter().any(|item| item.endpoint.port == port && item.status == DiscoveryStatus::ConfirmedDiscovered && item.source == crate::domain::exporter_discovery::DiscoverySource::EndpointProbe));
        assert!(
            result
                .report
                .endpoints
                .iter()
                .any(|item| item.endpoint.port == denied_port
                    && item.status == DiscoveryStatus::Skipped
                    && item.reason == reason::OUT_OF_SCOPE)
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), denied_listener.accept())
                .await
                .is_err()
        );
        assert!(server.await.unwrap());
    }

    #[test]
    fn equivalent_extra_spellings_share_one_approved_identity() {
        let mut host = sample_host();
        host.host_id = uuid::Uuid::from_u128(4);
        host.host_address = "127.0.0.1".into();
        host.monitoring.scrapes.clear();
        let approved: ExtraEndpoint = serde_json::from_value(json!({
            "host":"127.0.0.1", "port":9100, "scheme":"http", "path":"/metrics"
        }))
        .unwrap();
        let alias: ExtraEndpoint = serde_json::from_value(json!({
            "host":"127.0.0.1", "port":9100, "scheme":"HTTP", "path":"metrics"
        }))
        .unwrap();
        let mut collection = collection_for(&host, 9100);
        collection.options.extra_endpoints = vec![alias, approved.clone()];
        collection.validate().unwrap();
        let (targets, denied) = probe_targets_for_run(
            &host,
            &[],
            &collection,
            &DiscoveryProbeAdmission {
                approved_extra_endpoints: vec![approved],
            },
        )
        .unwrap();
        assert_eq!(targets.len(), 1);
        assert!(denied.is_empty());
        assert_eq!(targets[0].endpoint.scheme, "http");
        assert_eq!(targets[0].endpoint.path, "/metrics");
    }

    #[test]
    fn observable_addresses_are_bounded_to_host_identities() {
        let host = sample_host();
        let addresses = observable_addresses(&host);
        assert!(addresses.contains(&"10.0.0.10".to_string()));
        assert!(!addresses.iter().any(|value| value == "db-01"));
    }

    #[test]
    fn declared_endpoints_use_configured_scrapes_only() {
        let mut host = sample_host();
        host.host_id = uuid::Uuid::from_u128(1);
        host.monitoring.scrapes = vec![
            crate::domain::host::MonitoringScrapeConfig {
                enabled: Some(true),
                port: Some(9100),
                scheme: Some("http".to_string()),
                metrics_path: Some("metrics".to_string()),
                ..Default::default()
            },
            crate::domain::host::MonitoringScrapeConfig {
                enabled: Some(false),
                port: Some(9200),
                ..Default::default()
            },
        ];
        let declared = declared_endpoints(&host);
        assert_eq!(declared.len(), 1);
        assert_eq!(declared[0].endpoint.port, 9100);
        assert_eq!(declared[0].endpoint.path, "/metrics");
    }
}
