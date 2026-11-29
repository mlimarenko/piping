//! Provider HTTP clients: Prometheus-compatible instant queries,
//! Alertmanager/vmalert active-alert reads, and the Zabbix JSON-RPC family.
//! Persisted domain sources run against an SSRF-pinned `reqwest` client built
//! by [`metric_query_http_client`]. The global settings URL is intentionally
//! unpinned: it comes from trusted deployment configuration (`PIPING_*` or the
//! config file), not from a runtime user request.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use serde_json::Value;
use uuid::Uuid;

use super::super::domain::alerts::{AlertProvider, alert_provider_query_url};
use super::super::domain::correlation::scope_prometheus_metric_to_host;
use super::super::domain::host::{
    DiscoveryHost, ManagedHostBinding, MonitoringMetricDescriptor, ZabbixMetricItem,
    ZabbixMetricItemCatalog, descriptor_query_type,
};
use super::super::domain::source::{
    PinnedMonitoringResolution, ResolvedMetricQuerySource, zabbix_max_age_seconds,
};
use super::super::domain::templating::render_zabbix_host_selector;
use piping_inventory_domain::observability::metrics::{self, ExternalTarget};

pub fn metric_query_http_client(
    pinned_resolution: Option<&PinnedMonitoringResolution>,
) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if let Some(pinned_resolution) = pinned_resolution {
        builder = builder
            .no_proxy()
            .resolve_to_addrs(&pinned_resolution.host, &pinned_resolution.addrs);
    }
    builder.build().map_err(|error| error.to_string())
}

fn trimmed_token(token: Option<&str>) -> Option<&str> {
    token.map(str::trim).filter(|value| !value.is_empty())
}

fn prometheus_query_url(query_url: &str, metric_query: &str) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse(query_url).map_err(|error| error.to_string())?;
    url.query_pairs_mut().append_pair("query", metric_query);
    Ok(url)
}

fn decode_provider_json_response(
    status: reqwest::StatusCode,
    body: &[u8],
    endpoint_name: &str,
) -> Result<Value, String> {
    let value = serde_json::from_slice::<Value>(body).map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(format!("{endpoint_name} returned HTTP {status}"));
    }
    Ok(value)
}

fn active_alert_request_url(
    provider: AlertProvider,
    query_url: &str,
) -> Result<reqwest::Url, String> {
    reqwest::Url::parse(&alert_provider_query_url(provider, query_url))
        .map_err(|error| error.to_string())
}

/// Fetch a host's latest Prometheus-compatible metric and, for a fleet-capable
/// descriptor, reduce the vector to that host.
///
/// `executed_query` is what is sent upstream (the descriptor with `$host*`
/// already substituted); `descriptor_query` is the configured template, which
/// is what decides list capability. They differ exactly when the descriptor is
/// per-host templated, in which case the returned vector is already scoped.
pub async fn fetch_latest_prometheus_metric_for_host(
    client: &reqwest::Client,
    source: &ResolvedMetricQuerySource,
    executed_query: &str,
    descriptor_query: &str,
    host: Option<&DiscoveryHost>,
) -> Result<Value, String> {
    fetch_latest_prometheus_metric(client, source, executed_query)
        .await
        .map(|value| scope_prometheus_metric_to_host(value, source, host, descriptor_query))
}

pub async fn fetch_latest_prometheus_metric(
    client: &reqwest::Client,
    source: &ResolvedMetricQuerySource,
    metric_query: &str,
) -> Result<Value, String> {
    let url = prometheus_query_url(&source.query_url, metric_query)?;
    let mut call = metrics::start_external_call(ExternalTarget::Monitoring, "metric_query");

    let mut request = client.get(url);
    if let Some(token) = trimmed_token(source.token.as_deref()) {
        request = request.bearer_auth(token);
    }

    let response = request
        .timeout(Duration::from_millis(source.timeout_ms))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let body = response.bytes().await.map_err(|error| error.to_string())?;
    let decoded = decode_provider_json_response(status, &body, "query endpoint");
    if decoded.is_ok() {
        call.succeeded();
    }
    decoded
}

/// Query a resolved alert source once for its active alerts and return the raw
/// provider JSON. Alertmanager/vmalert use a `GET` against the appended alerts
/// path; Zabbix posts a `problem.get` JSON-RPC envelope to the base URL.
pub async fn fetch_active_alerts(
    client: &reqwest::Client,
    source: &ResolvedMetricQuerySource,
    provider: AlertProvider,
) -> Result<Value, String> {
    if provider == AlertProvider::Zabbix {
        let params = serde_json::json!({
            "output": ["eventid", "name", "severity", "clock", "source", "object", "objectid"],
            "recent": false,
            "sortfield": ["eventid"],
            "sortorder": "DESC"
        });
        return zabbix_rpc(client, source, "problem.get", params).await;
    }

    let url = active_alert_request_url(provider, &source.query_url)?;
    let mut call = metrics::start_external_call(ExternalTarget::Monitoring, "active_alerts");
    let mut request = client.get(url);
    if let Some(token) = trimmed_token(source.token.as_deref()) {
        request = request.bearer_auth(token);
    }

    let response = request
        .timeout(Duration::from_millis(source.timeout_ms))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let body = response.bytes().await.map_err(|error| error.to_string())?;
    let decoded = decode_provider_json_response(status, &body, "alert endpoint");
    if decoded.is_ok() {
        call.succeeded();
    }
    decoded
}

/// Resolve trigger identities to their actual Zabbix hosts. Missing or malformed
/// trigger rows fail the whole read: an incomplete answer cannot clear caches.
pub async fn fetch_zabbix_trigger_hosts(
    client: &reqwest::Client,
    source: &ResolvedMetricQuerySource,
    trigger_ids: &[String],
) -> Result<HashMap<String, Vec<String>>, String> {
    let mut hosts = HashMap::new();
    for batch in trigger_ids.chunks(ZABBIX_BATCH_HOST_LIMIT) {
        let result = zabbix_rpc(
            client,
            source,
            "trigger.get",
            serde_json::json!({
                "triggerids": batch,
                "output": ["triggerid"],
                "selectHosts": ["hostid"]
            }),
        )
        .await?;
        merge_zabbix_trigger_batch(batch, &result, &mut hosts)?;
    }
    Ok(hosts)
}

fn merge_zabbix_trigger_batch(
    batch: &[String],
    result: &Value,
    hosts: &mut HashMap<String, Vec<String>>,
) -> Result<(), String> {
    let requested = batch.iter().cloned().collect::<BTreeSet<_>>();
    for row in zabbix_response_rows(result, "trigger.get")? {
        let id = zabbix_row_identity(row, "triggerid")?;
        if !requested.contains(&id) || hosts.contains_key(&id) {
            return Err(
                "Zabbix trigger.get returned an unexpected or duplicate trigger".to_string(),
            );
        }
        let rows = row
            .get("hosts")
            .and_then(Value::as_array)
            .ok_or_else(|| "Zabbix trigger.get omitted hosts".to_string())?;
        let ids = rows
            .iter()
            .map(|host| zabbix_row_identity(host, "hostid"))
            .collect::<Result<BTreeSet<_>, _>>()?;
        hosts.insert(id, ids.into_iter().collect());
    }
    if batch.iter().any(|id| !hosts.contains_key(id)) {
        return Err("Zabbix trigger.get omitted requested triggers".to_string());
    }
    Ok(())
}

/// Zabbix `item.get` output columns shared by every lookup shape.
const ZABBIX_ITEM_OUTPUT: [&str; 11] = [
    "itemid",
    "hostid",
    "name",
    "key_",
    "lastvalue",
    "lastclock",
    "value_type",
    "units",
    "status",
    "error",
    "state",
];

/// Row bound for a single-host lookup: one match plus one row proving
/// ambiguity. A provider that returns both rows can never be resolved by
/// taking the first one.
const ZABBIX_AMBIGUITY_LIMIT: usize = 2;

/// Upper bound on hosts one batch resolution accepts; the poller chunks above
/// it because the item row budget grows with the host count.
pub const ZABBIX_BATCH_HOST_LIMIT: usize = 100;

/// The poller's text projection bound; an explicit `text`/`log` descriptor
/// carries at most this many raw value bytes.
const ZABBIX_TEXT_VALUE_MAX_BYTES: usize = 4096;

/// Build one `item.get` request for a set of hosts that share the descriptor's
/// query type.
///
/// Every shape carries `hostids`, including `itemids`: an item id alone is not
/// scoped to a host, so without it a foreign item is returned and attributed to
/// the requested host. `limit` is the caller's row budget, sized to detect
/// ambiguity instead of quietly keeping the first row.
fn zabbix_item_params(
    query_type: &str,
    host_ids: &[String],
    selectors: &[String],
    monitored_only: bool,
    limit: usize,
) -> Value {
    let mut params = serde_json::json!({
        "output": ZABBIX_ITEM_OUTPUT,
        "hostids": host_ids,
        "limit": limit,
    });
    if let Some(object) = params.as_object_mut() {
        match query_type {
            "zabbix_itemid" => {
                object.insert("itemids".to_string(), serde_json::json!(selectors));
            }
            "zabbix_item_name" => {
                // `search` patterns for one field are glued with AND unless
                // `searchByAny` is set (`zbx_db_search` in
                // `ui/include/db.inc.php`), and the batch carries one pattern
                // per host. Without this, every rendered selector must match
                // the same item and the batch finds nothing.
                object.insert("searchByAny".to_string(), Value::Bool(true));
                object.insert(
                    "search".to_string(),
                    serde_json::json!({ "name": selectors }),
                );
                object.insert("sortfield".to_string(), Value::String("name".to_string()));
            }
            _ => {
                object.insert(
                    "filter".to_string(),
                    serde_json::json!({ "key_": selectors }),
                );
                object.insert("sortfield".to_string(), Value::String("name".to_string()));
            }
        }
        if monitored_only {
            object.insert("monitored".to_string(), Value::Bool(true));
        }
    }
    params
}

/// A Zabbix object identity: a decimal integer the API returns as a string.
fn zabbix_row_identity(row: &Value, field: &str) -> Result<String, String> {
    let identity = match row.get(field) {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(Value::Number(number)) if number.is_u64() => number.to_string(),
        _ => String::new(),
    };
    if identity.is_empty() || !identity.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "Zabbix API response row has no valid `{field}` identity"
        ));
    }
    Ok(identity)
}

fn zabbix_response_rows<'a>(result: &'a Value, method: &str) -> Result<&'a [Value], String> {
    result
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| format!("Zabbix {method} result was not an array"))
}

fn zabbix_string_field(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Group `host.get` rows by the filtered selector so an ambiguous selector is
/// visible instead of being collapsed to its first row.
fn zabbix_hosts_by_selector<'a>(
    rows: &'a [Value],
    filter_key: &str,
) -> Result<BTreeMap<String, Vec<&'a Value>>, String> {
    let mut grouped: BTreeMap<String, Vec<&'a Value>> = BTreeMap::new();
    for row in rows {
        let selector = row
            .get(filter_key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|selector| !selector.is_empty())
            .ok_or_else(|| {
                format!("Zabbix host.get returned a row without a valid `{filter_key}`")
            })?;
        zabbix_row_identity(row, "hostid")?;
        grouped.entry(selector.to_string()).or_default().push(row);
    }
    Ok(grouped)
}

fn zabbix_host_id_for_selector(
    grouped: &BTreeMap<String, Vec<&Value>>,
    selector: &str,
) -> Result<Option<String>, String> {
    match grouped.get(selector).map(Vec::as_slice) {
        None => Ok(None),
        Some([row]) => Ok(Some(zabbix_row_identity(row, "hostid")?)),
        Some(_) => Err(format!(
            "Zabbix host `{selector}` is ambiguous: more than one host matched"
        )),
    }
}

/// Whether the source selects Zabbix hosts by interface address instead of by
/// technical or visible name.
fn zabbix_host_match_is_address(source: &ResolvedMetricQuerySource) -> bool {
    matches!(
        json_string_option(&source.options, &["host_match"]).as_deref(),
        Some("host_address")
    )
}

/// An address selector must be an IP: it is compared against `host.get`
/// interface addresses, never against technical or visible names.
fn zabbix_address_selector(
    source: &ResolvedMetricQuerySource,
    host: &DiscoveryHost,
) -> Result<String, String> {
    let selector = zabbix_rendered_host_selector(source, host)?;
    if selector.parse::<std::net::IpAddr>().is_err() {
        return Err(format!(
            "Zabbix host address `{selector}` for host `{}` is not an IP address",
            host.host_name
        ));
    }
    Ok(selector)
}

/// Group `host.get` rows by every interface address they own.
///
/// The requested address is only accepted when a returned host actually
/// exposes it as an interface address. A host that merely shares the technical
/// or visible name does not match.
fn zabbix_hosts_by_ip<'a>(rows: &'a [Value]) -> Result<BTreeMap<String, Vec<&'a Value>>, String> {
    let mut grouped: BTreeMap<String, Vec<&'a Value>> = BTreeMap::new();
    for row in rows {
        zabbix_row_identity(row, "hostid")?;
        let interfaces = row
            .get("interfaces")
            .and_then(Value::as_array)
            .filter(|interfaces| !interfaces.is_empty())
            .ok_or_else(|| "Zabbix host.get returned a host without its interfaces".to_string())?;
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for interface in interfaces {
            let Some(ip) = interface
                .get("ip")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|ip| !ip.is_empty())
            else {
                continue;
            };
            if seen.insert(ip) {
                grouped.entry(ip.to_string()).or_default().push(row);
            }
        }
    }
    Ok(grouped)
}

/// An explicitly configured `zabbix_hostid` is an identity, not a display
/// name: it must render to a decimal Zabbix host id, never to an empty string,
/// a Piping UUID or a host name.
fn zabbix_explicit_host_id(rendered: &str, host_name: &str) -> Result<String, String> {
    let identity = rendered.trim();
    if identity.is_empty() || !identity.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "Zabbix hostid `{rendered}` configured for host `{host_name}` is not a valid Zabbix host ID"
        ));
    }
    Ok(identity.to_string())
}

fn zabbix_rendered_host_selector(
    source: &ResolvedMetricQuerySource,
    host: &DiscoveryHost,
) -> Result<String, String> {
    let selector = zabbix_host_selector(source, host);
    if selector.trim().is_empty() {
        return Err(format!(
            "Zabbix host selector is empty for host `{}`",
            host.host_name
        ));
    }
    Ok(selector)
}

fn zabbix_rendered_item_selector(
    descriptor: &MonitoringMetricDescriptor,
    host: &DiscoveryHost,
) -> Result<String, String> {
    let selector = render_zabbix_host_selector(&descriptor.query, host);
    if selector.trim().is_empty() {
        return Err(format!(
            "Zabbix item selector is empty for host `{}`",
            host.host_name
        ));
    }
    Ok(selector)
}

/// Pick the single `item.get` row that belongs to `host_id` and matches the
/// descriptor's selector.
///
/// This is the one mapping rule for the instant, history and batch paths. It
/// fails closed: a missing row, a row owned by another Zabbix host and two
/// matching rows are all errors, never a silent first-row pick.
fn select_zabbix_item(
    rows: &[Value],
    host_id: &str,
    query_type: &str,
    selector: &str,
    host_name: &str,
) -> Result<Value, String> {
    let mut matched: Vec<&Value> = Vec::new();
    let mut foreign_hosts: BTreeSet<String> = BTreeSet::new();
    for row in rows {
        let item_id = zabbix_row_identity(row, "itemid")?;
        let row_host_id = zabbix_row_identity(row, "hostid")?;
        let selector_matches = match query_type {
            "zabbix_itemid" => item_id == selector,
            "zabbix_item_name" => row
                .get("name")
                .and_then(Value::as_str)
                .map(|name| name.to_lowercase().contains(&selector.to_lowercase()))
                .unwrap_or(false),
            _ => row.get("key_").and_then(Value::as_str) == Some(selector),
        };
        if !selector_matches {
            continue;
        }
        if row_host_id == host_id {
            matched.push(row);
        } else {
            foreign_hosts.insert(row_host_id);
        }
    }
    match matched.as_slice() {
        [item] => Ok((*item).clone()),
        [] if query_type == "zabbix_itemid" && !foreign_hosts.is_empty() => {
            let owners = foreign_hosts
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("`, `");
            Err(format!(
                "Zabbix item `{selector}` belongs to Zabbix host `{owners}` and cannot be read for host `{host_name}`"
            ))
        }
        [] => Err(format!(
            "Zabbix item `{selector}` was not found for host `{host_name}`"
        )),
        _ => Err(format!(
            "Zabbix item `{selector}` is ambiguous for host `{host_name}`: more than one item matched"
        )),
    }
}

/// List a bounded, host-scoped catalog of Zabbix items for the metric selector.
///
/// The host is resolved through the same identity path as current and history
/// reads, including an explicit managed hostid. `item.get` carries that hostid,
/// searches name and key_ with `searchByAny`, and asks for one row beyond the
/// public bound so `has_more` is truthful. A row that names another host is a
/// provider defect and fails closed; no values or secret fields are requested.
pub async fn list_zabbix_metric_items(
    client: &reqwest::Client,
    source: &ResolvedMetricQuerySource,
    host: &DiscoveryHost,
    search: &str,
) -> Result<ZabbixMetricItemCatalog, String> {
    if search.len() > 128 {
        return Err("Zabbix item search is longer than 128 characters".to_string());
    }
    let host_id = resolve_zabbix_host_id(client, source, host).await?;
    let result = zabbix_rpc(
        client,
        source,
        "item.get",
        serde_json::json!({
            "hostids": [host_id],
            "output": ["itemid", "hostid", "name", "key_", "units", "value_type"],
            "search": {"name": search, "key_": search},
            "searchByAny": true,
            "sortfield": "name",
            "limit": 101,
        }),
    )
    .await?;
    let rows = zabbix_response_rows(&result, "item.get")?;
    let mut items = Vec::with_capacity(rows.len().min(101));
    let mut seen = BTreeSet::new();
    for row in rows {
        let row_host_id = zabbix_row_identity(row, "hostid")?;
        if row_host_id != host_id {
            return Err(format!(
                "Zabbix item belongs to host `{row_host_id}` and cannot be listed for host `{}`",
                host.host_name
            ));
        }
        let itemid = zabbix_row_identity(row, "itemid")?;
        if !seen.insert(itemid.clone()) {
            continue;
        }
        let name = zabbix_string_field(row.get("name"))
            .ok_or_else(|| "Zabbix item row has no name".to_string())?;
        let key = zabbix_string_field(row.get("key_"))
            .ok_or_else(|| "Zabbix item row has no key_".to_string())?;
        let units = zabbix_string_field(row.get("units")).unwrap_or_default();
        let value_type = match row.get("value_type") {
            Some(Value::String(value)) => value.clone(),
            Some(Value::Number(value)) => value.to_string(),
            _ => return Err("Zabbix item row has no value_type".to_string()),
        };
        items.push(ZabbixMetricItem {
            itemid,
            name,
            key,
            units,
            value_type,
        });
    }
    items.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.itemid.cmp(&right.itemid))
    });
    let has_more = items.len() > 100;
    items.truncate(100);
    Ok(ZabbixMetricItemCatalog { items, has_more })
}

/// Resolve a single Zabbix `item.get` row for a descriptor on a host.
///
/// Returns `(item, executed_query, zabbix_host_id)`. Shared by both the
/// instant ([`fetch_latest_zabbix_metric`]) and range (`fetch_zabbix_range`)
/// paths so the item-resolution logic lives in exactly one place. Historical
/// reads accept an old item: current-value freshness is checked only by the
/// latest-value envelope, because `history.get` legitimately reads items that
/// stopped reporting.
pub async fn resolve_zabbix_item(
    client: &reqwest::Client,
    source: &ResolvedMetricQuerySource,
    descriptor: &MonitoringMetricDescriptor,
    host: &DiscoveryHost,
) -> Result<(Value, String, String), String> {
    let host_id = resolve_zabbix_host_id(client, source, host).await?;
    let query_type = descriptor_query_type(descriptor);
    let executed_query = zabbix_rendered_item_selector(descriptor, host)?;
    let params = zabbix_item_params(
        query_type,
        std::slice::from_ref(&host_id),
        std::slice::from_ref(&executed_query),
        json_bool_option(&source.options, &["monitored_only"]).unwrap_or(true),
        ZABBIX_AMBIGUITY_LIMIT,
    );

    let result = zabbix_rpc(client, source, "item.get", params).await?;
    let rows = zabbix_response_rows(&result, "item.get")?;
    let item = select_zabbix_item(rows, &host_id, query_type, &executed_query, &host.host_name)?;

    Ok((item, executed_query, host_id))
}

fn zabbix_host_lookup_params(
    filter_key: &str,
    host_selectors: &[String],
    group_ids: &[String],
    limit: usize,
    include_interfaces: bool,
) -> Value {
    let mut params = serde_json::json!({
        "output": ["hostid", "host", "name"],
        "filter": { filter_key: host_selectors },
        "limit": limit
    });
    if let Some(object) = params.as_object_mut() {
        if include_interfaces {
            object.insert("selectInterfaces".to_string(), serde_json::json!(["ip"]));
        }
        if !group_ids.is_empty() {
            object.insert(
                "groupids".to_string(),
                Value::Array(group_ids.iter().cloned().map(Value::String).collect()),
            );
        }
    }
    params
}

/// Read a host's current Zabbix metric.
///
/// The envelope is the only place a current value is validated: an item in a
/// not-supported state or of an unsupported value type fails, a numeric
/// descriptor needs a finite `lastvalue`, an explicit `text`/`log` descriptor
/// keeps a bounded raw value, and `lastclock` must be a positive, not-future
/// timestamp within the source's `max_age_seconds` freshness window. Item
/// resolution itself stays freshness-agnostic so the history path can still
/// read an idle item.
pub async fn fetch_latest_zabbix_metric(
    client: &reqwest::Client,
    source: &ResolvedMetricQuerySource,
    descriptor: &MonitoringMetricDescriptor,
    host: &DiscoveryHost,
) -> Result<(Value, String), String> {
    let max_age_seconds = zabbix_max_age_seconds(&source.options)?;
    let (item, executed_query, host_id) =
        resolve_zabbix_item(client, source, descriptor, host).await?;
    let envelope = zabbix_current_metric_envelope(
        descriptor,
        host,
        &host_id,
        &item,
        &executed_query,
        max_age_seconds,
        chrono::Utc::now().timestamp(),
    )?;

    Ok((envelope, executed_query))
}

fn managed_binding_for_source<'a>(
    host: &'a DiscoveryHost,
    source: &ResolvedMetricQuerySource,
) -> Option<&'a super::super::domain::host::ManagedHostBinding> {
    let source_id = source.query_source_id?;
    let mut matching: Vec<&super::super::domain::host::ManagedHostBinding> = host
        .monitoring
        .managed_bindings
        .iter()
        .filter(|binding| binding.query_source_id == source_id)
        .collect();
    matching.sort_by_key(|binding| binding.retired);
    matching.first().copied()
}

fn managed_binding_hostid(
    binding: &super::super::domain::host::ManagedHostBinding,
    host: &DiscoveryHost,
) -> Result<String, String> {
    if binding.retired || binding.state == "retired" {
        return Err(format!(
            "Zabbix binding for host `{}` is retired; refusing name fallback",
            host.host_name
        ));
    }
    let hostid = binding.zabbix_hostid.as_deref().ok_or_else(|| {
        format!(
            "Zabbix binding for host `{}` has no hostid yet; refusing name fallback",
            host.host_name
        )
    })?;
    zabbix_explicit_host_id(hostid, &host.host_name)
}

/// Metrics retain template support; alert identity must be a literal host ID.
#[derive(Clone, Copy)]
pub enum ZabbixHostIdUse {
    Metric,
    Alert,
}

/// Resolve a managed or explicitly configured source-scoped host identity.
/// Absence is distinct from an invalid or retired binding.
pub fn stable_zabbix_host_id(
    source: &ResolvedMetricQuerySource,
    host: &DiscoveryHost,
    usage: ZabbixHostIdUse,
) -> Result<Option<String>, String> {
    let identity = if let Some(binding) = managed_binding_for_source(host, source) {
        Some(managed_binding_hostid(binding, host)?)
    } else if let Some(template) = json_string_option(&source.options, &["zabbix_hostid", "hostid"])
    {
        let rendered = match usage {
            ZabbixHostIdUse::Metric => render_zabbix_host_selector(&template, host),
            ZabbixHostIdUse::Alert => template,
        };
        Some(zabbix_explicit_host_id(&rendered, &host.host_name)?)
    } else {
        None
    };
    match (usage, identity) {
        (ZabbixHostIdUse::Alert, Some(identity)) => identity
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .map(|id| Some(id.to_string()))
            .ok_or_else(|| "Zabbix alert host ID must be a positive 64-bit identity".to_string()),
        (_, identity) => Ok(identity),
    }
}

async fn resolve_zabbix_host_id(
    client: &reqwest::Client,
    source: &ResolvedMetricQuerySource,
    host: &DiscoveryHost,
) -> Result<String, String> {
    if let Some(host_id) = stable_zabbix_host_id(source, host, ZabbixHostIdUse::Metric)? {
        return Ok(host_id);
    }

    let address_mode = zabbix_host_match_is_address(source);
    let host_selector = if address_mode {
        zabbix_address_selector(source, host)?
    } else {
        zabbix_rendered_host_selector(source, host)?
    };
    let group_ids = json_string_array_option(&source.options, &["zabbix_groupids", "groupids"]);
    let filter_keys: &[&str] = if address_mode {
        &["ip"]
    } else {
        &["host", "name"]
    };
    for filter_key in filter_keys {
        let params = zabbix_host_lookup_params(
            filter_key,
            std::slice::from_ref(&host_selector),
            &group_ids,
            ZABBIX_AMBIGUITY_LIMIT,
            address_mode,
        );
        let result = zabbix_rpc(client, source, "host.get", params).await?;
        let rows = zabbix_response_rows(&result, "host.get")?;
        let grouped = if address_mode {
            zabbix_hosts_by_ip(rows)?
        } else {
            zabbix_hosts_by_selector(rows, filter_key)?
        };
        if let Some(host_id) = zabbix_host_id_for_selector(&grouped, &host_selector)? {
            return Ok(host_id);
        }
    }

    Err(format!("Zabbix host `{host_selector}` was not found"))
}

/// Resolve the Zabbix host id for every supplied Piping host with batched
/// `host.get` requests.
///
/// Explicit `zabbix_hostid` templates are rendered per host and validated as
/// host identities. Otherwise the `host` filter is queried for all selectors
/// at once, and only the selectors it did not match are retried against `name`,
/// mirroring the single-host fallback. Per-host outcomes are returned as inner
/// results; a transport failure, a malformed provider row or a truncated host
/// result is an outer error because it leaves the whole batch unattributable.
pub async fn resolve_zabbix_host_ids(
    client: &reqwest::Client,
    source: &ResolvedMetricQuerySource,
    hosts: &[DiscoveryHost],
) -> Result<HashMap<Uuid, Result<String, String>>, String> {
    let mut resolved: HashMap<Uuid, Result<String, String>> = HashMap::with_capacity(hosts.len());
    if hosts.is_empty() {
        return Ok(resolved);
    }

    let mut unmanaged: Vec<&DiscoveryHost> = Vec::with_capacity(hosts.len());
    for host in hosts {
        match stable_zabbix_host_id(source, host, ZabbixHostIdUse::Metric) {
            Ok(Some(host_id)) => {
                resolved.insert(host.host_id, Ok(host_id));
            }
            Ok(None) => unmanaged.push(host),
            Err(error) => {
                resolved.insert(host.host_id, Err(error));
            }
        }
    }
    if unmanaged.is_empty() {
        return Ok(resolved);
    }

    let mut unresolved: Vec<(Uuid, String)> = Vec::with_capacity(unmanaged.len());
    let address_mode = zabbix_host_match_is_address(source);
    for host in unmanaged {
        let selector = if address_mode {
            zabbix_address_selector(source, host)
        } else {
            zabbix_rendered_host_selector(source, host)
        };
        match selector {
            Ok(selector) => unresolved.push((host.host_id, selector)),
            Err(error) => {
                resolved.insert(host.host_id, Err(error));
            }
        }
    }

    let group_ids = json_string_array_option(&source.options, &["zabbix_groupids", "groupids"]);
    let filter_keys: &[&str] = if address_mode {
        &["ip"]
    } else {
        &["host", "name"]
    };
    for filter_key in filter_keys {
        if unresolved.is_empty() {
            break;
        }
        let selectors = unresolved
            .iter()
            .map(|(_, selector)| selector.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let limit = selectors.len().saturating_mul(2).saturating_add(1);
        let params =
            zabbix_host_lookup_params(filter_key, &selectors, &group_ids, limit, address_mode);
        let result = zabbix_rpc(client, source, "host.get", params).await?;
        let rows = zabbix_response_rows(&result, "host.get")?;
        if rows.len() >= limit {
            return Err(format!(
                "Zabbix host.get result was truncated at the {limit}-row batch limit; narrow the batch instead of accepting a partial host list"
            ));
        }
        let grouped = if address_mode {
            zabbix_hosts_by_ip(rows)?
        } else {
            zabbix_hosts_by_selector(rows, filter_key)?
        };
        let mut still_unresolved = Vec::new();
        for (host_uuid, selector) in unresolved {
            match zabbix_host_id_for_selector(&grouped, &selector) {
                Ok(Some(host_id)) => {
                    resolved.insert(host_uuid, Ok(host_id));
                }
                Ok(None) => still_unresolved.push((host_uuid, selector)),
                Err(error) => {
                    resolved.insert(host_uuid, Err(error));
                }
            }
        }
        unresolved = still_unresolved;
    }
    for (host_uuid, selector) in unresolved {
        resolved.insert(
            host_uuid,
            Err(format!("Zabbix host `{selector}` was not found")),
        );
    }

    Ok(resolved)
}

/// How a descriptor's current value is interpreted.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ZabbixCurrentValueKind {
    Numeric,
    Text,
}

/// Descriptor `value_type` decides the current-value contract: an explicit
/// `text`/`log` metric keeps its textual value, everything else is numeric.
/// This mirrors the poller's scalar projection so both paths accept the same
/// descriptors.
fn zabbix_current_value_kind(descriptor: &MonitoringMetricDescriptor) -> ZabbixCurrentValueKind {
    if matches!(descriptor.value_type.as_deref(), Some("text" | "log")) {
        ZabbixCurrentValueKind::Text
    } else {
        ZabbixCurrentValueKind::Numeric
    }
}

/// Validate an item's current value and return its raw value plus clock.
///
/// A numeric descriptor accepts only Zabbix numeric value types (`0` float,
/// `3` unsigned) with a finite `lastvalue`. An explicit `text`/`log` descriptor
/// accepts the textual value types (`1` character, `2` log, `4` text) as well as
/// numeric ones, bounds the raw value at [`ZABBIX_TEXT_VALUE_MAX_BYTES`] and
/// still rejects binary items (`5`). Both kinds reject a not-supported item
/// state and require a positive, not-future `lastclock` strictly inside the
/// source's `max_age_seconds` freshness window: the boundary itself is expired,
/// matching the poller's scalar expiry (`observed_at + ttl <= now`).
fn zabbix_current_value(
    item: &Value,
    kind: ZabbixCurrentValueKind,
    host_name: &str,
    selector: &str,
    max_age_seconds: u64,
    now_unix: i64,
) -> Result<(String, String), String> {
    if let Some(state) = zabbix_string_field(item.get("state"))
        && state != "0"
    {
        return Err(format!(
            "Zabbix item `{selector}` for host `{host_name}` is in an unsupported state `{state}`"
        ));
    }
    let value_type = zabbix_string_field(item.get("value_type")).ok_or_else(|| {
        format!("Zabbix item `{selector}` for host `{host_name}` has no `value_type`")
    })?;
    let supported = match kind {
        ZabbixCurrentValueKind::Numeric => matches!(value_type.as_str(), "0" | "3"),
        ZabbixCurrentValueKind::Text => matches!(value_type.as_str(), "0" | "1" | "2" | "3" | "4"),
    };
    if !supported {
        return Err(format!(
            "Zabbix item `{selector}` for host `{host_name}` has unsupported value type `{value_type}`"
        ));
    }
    let value = match kind {
        ZabbixCurrentValueKind::Numeric => {
            let value = zabbix_string_field(item.get("lastvalue")).ok_or_else(|| {
                format!("Zabbix item `{selector}` for host `{host_name}` has no current value")
            })?;
            if value
                .parse::<f64>()
                .map(|parsed| !parsed.is_finite())
                .unwrap_or(true)
            {
                return Err(format!(
                    "Zabbix item `{selector}` for host `{host_name}` returned a non-numeric current value"
                ));
            }
            value
        }
        ZabbixCurrentValueKind::Text => {
            let value = item
                .get("lastvalue")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    format!("Zabbix item `{selector}` for host `{host_name}` has no current value")
                })?;
            if value.len() > ZABBIX_TEXT_VALUE_MAX_BYTES {
                return Err(format!(
                    "Zabbix item `{selector}` for host `{host_name}` returned a current value longer than {ZABBIX_TEXT_VALUE_MAX_BYTES} bytes"
                ));
            }
            value.to_string()
        }
    };
    let clock = zabbix_string_field(item.get("lastclock"))
        .and_then(|text| text.parse::<i64>().ok())
        .filter(|clock| *clock > 0)
        .ok_or_else(|| {
            format!("Zabbix item `{selector}` for host `{host_name}` has no valid `lastclock`")
        })?;
    if clock > now_unix {
        return Err(format!(
            "Zabbix item `{selector}` for host `{host_name}` reports a `lastclock` in the future"
        ));
    }
    // The poller's scalar projection expires a sample when
    // `observed_at + ttl <= now`, so equality is already expired here too.
    if now_unix.saturating_sub(clock) >= max_age_seconds as i64 {
        return Err(format!(
            "Zabbix item `{selector}` for host `{host_name}` current value is outside the {max_age_seconds}-second freshness window"
        ));
    }
    Ok((value, clock.to_string()))
}

/// The provider envelope for one current Zabbix scalar.
fn zabbix_current_metric_envelope(
    descriptor: &MonitoringMetricDescriptor,
    host: &DiscoveryHost,
    host_id: &str,
    item: &Value,
    selector: &str,
    max_age_seconds: u64,
    now_unix: i64,
) -> Result<Value, String> {
    let (value, clock) = zabbix_current_value(
        item,
        zabbix_current_value_kind(descriptor),
        &host.host_name,
        selector,
        max_age_seconds,
        now_unix,
    )?;

    Ok(serde_json::json!({
        "provider": "zabbix",
        "host": {
            "piping_host_id": host.host_id,
            "piping_host_name": host.host_name,
            "zabbix_hostid": host_id
        },
        "item": item,
        "value": value,
        "clock": clock
    }))
}

/// Read current Zabbix metrics for a batch of Piping hosts.
///
/// One `host.get` covers every host selector and one `item.get` covers every
/// host id and descriptor selector, instead of a request per host. The outer
/// error is a source or transport failure (or a truncated/ malformed provider
/// result); every supplied host otherwise gets an inner result carrying either
/// its envelope and executed selector or the per-host mapping error. The map is
/// keyed by Piping host id, so hosts are resolved once per id.
///
/// The same ambiguity, cross-host and current-value rules as the single-host
/// path apply; there is no second mapping implementation.
pub async fn fetch_latest_zabbix_metrics(
    client: &reqwest::Client,
    source: &ResolvedMetricQuerySource,
    descriptor: &MonitoringMetricDescriptor,
    hosts: &[DiscoveryHost],
) -> Result<HashMap<Uuid, Result<(Value, String), String>>, String> {
    if hosts.len() > ZABBIX_BATCH_HOST_LIMIT {
        return Err(format!(
            "Zabbix batch metric resolution accepts at most {ZABBIX_BATCH_HOST_LIMIT} hosts per request, got {}",
            hosts.len()
        ));
    }

    let max_age_seconds = zabbix_max_age_seconds(&source.options)?;
    let host_ids = resolve_zabbix_host_ids(client, source, hosts).await?;
    let query_type = descriptor_query_type(descriptor);
    let mut results: HashMap<Uuid, Result<(Value, String), String>> =
        HashMap::with_capacity(hosts.len());
    let mut pending: Vec<(&DiscoveryHost, String, String)> = Vec::with_capacity(hosts.len());

    for host in hosts {
        match host_ids.get(&host.host_id) {
            Some(Ok(host_id)) => match zabbix_rendered_item_selector(descriptor, host) {
                Ok(selector) => pending.push((host, host_id.clone(), selector)),
                Err(error) => {
                    results.insert(host.host_id, Err(error));
                }
            },
            Some(Err(error)) => {
                results.insert(host.host_id, Err(error.clone()));
            }
            None => {
                return Err(format!(
                    "Zabbix host resolution lost the mapping for host `{}`",
                    host.host_name
                ));
            }
        }
    }

    if !pending.is_empty() {
        let host_ids_in_batch = pending
            .iter()
            .map(|(_, host_id, _)| host_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let selectors = pending
            .iter()
            .map(|(_, _, selector)| selector.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let limit = pending.len().saturating_mul(2).saturating_add(1);
        let params = zabbix_item_params(
            query_type,
            &host_ids_in_batch,
            &selectors,
            json_bool_option(&source.options, &["monitored_only"]).unwrap_or(true),
            limit,
        );
        let result = zabbix_rpc(client, source, "item.get", params).await?;
        let rows = zabbix_response_rows(&result, "item.get")?;
        if rows.len() >= limit {
            return Err(format!(
                "Zabbix item.get result was truncated at the {limit}-row batch limit; narrow the batch instead of accepting a partial item list"
            ));
        }
        let now_unix = chrono::Utc::now().timestamp();
        for (host, host_id, selector) in pending {
            let outcome =
                select_zabbix_item(rows, &host_id, query_type, &selector, &host.host_name)
                    .and_then(|item| {
                        zabbix_current_metric_envelope(
                            descriptor,
                            host,
                            &host_id,
                            &item,
                            &selector,
                            max_age_seconds,
                            now_unix,
                        )
                    });
            results.insert(host.host_id, outcome.map(|envelope| (envelope, selector)));
        }
    }

    Ok(results)
}

#[derive(Debug, PartialEq)]
struct ZabbixRequestParts {
    payload: Value,
    bearer_token: Option<String>,
}

fn zabbix_request_parts(
    source: &ResolvedMetricQuerySource,
    method: &str,
    params: Value,
) -> ZabbixRequestParts {
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
        "id": 1
    });
    let bearer_token = trimmed_token(source.token.as_deref()).map(str::to_string);
    ZabbixRequestParts {
        payload,
        bearer_token,
    }
}

fn decode_zabbix_response(status: reqwest::StatusCode, body: &[u8]) -> Result<Value, String> {
    let value = serde_json::from_slice::<Value>(body).map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(format!("Zabbix API returned HTTP {status}"));
    }
    if let Some(error) = value.get("error") {
        return Err(format!("Zabbix API error: {error}"));
    }
    value
        .get("result")
        .cloned()
        .ok_or_else(|| "Zabbix API response did not include result".to_string())
}

fn zabbix_host_selector(source: &ResolvedMetricQuerySource, host: &DiscoveryHost) -> String {
    if let Some(template) = json_string_option(
        &source.options,
        &["zabbix_host", "host", "host_value", "host_template"],
    ) {
        return render_zabbix_host_selector(&template, host);
    }

    match json_string_option(&source.options, &["host_match"])
        .unwrap_or_else(|| "host_name".to_string())
        .as_str()
    {
        "host_address" => host.host_address.clone(),
        "host_id" => host.host_id.to_string(),
        _ => host.host_name.clone(),
    }
}

pub async fn zabbix_rpc(
    client: &reqwest::Client,
    source: &ResolvedMetricQuerySource,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    if let Some(auth_mode) = json_string_option(&source.options, &["auth_mode"])
        && auth_mode != "bearer"
    {
        return Err(format!(
            "Zabbix auth_mode `{auth_mode}` is not supported; Zabbix 7+ provisioning uses Bearer authentication"
        ));
    }
    let mut call = metrics::start_external_call(ExternalTarget::Monitoring, "zabbix_rpc");
    let parts = zabbix_request_parts(source, method, params);
    let mut request = client
        .post(&source.query_url)
        .timeout(Duration::from_millis(source.timeout_ms))
        .json(&parts.payload);
    if let Some(token) = parts.bearer_token.as_deref() {
        request = request.bearer_auth(token);
    }

    let response = request.send().await.map_err(|error| error.to_string())?;
    let status = response.status();
    let body = response.bytes().await.map_err(|error| error.to_string())?;
    let decoded = decode_zabbix_response(status, &body);
    if decoded.is_ok() {
        call.succeeded();
    }
    decoded
}

fn json_string_option(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value.get(*key).and_then(|value| match value {
            Value::String(value) => {
                let trimmed = value.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            Value::Number(value) => Some(value.to_string()),
            _ => None,
        })
    })
}

fn json_bool_option(value: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_bool))
}

fn json_string_array_option(value: &Value, keys: &[&str]) -> Vec<String> {
    keys.iter()
        .find_map(|key| value.get(*key))
        .and_then(|value| match value {
            Value::Array(items) => Some(
                items
                    .iter()
                    .filter_map(|item| match item {
                        Value::String(value) => {
                            let trimmed = value.trim();
                            (!trimmed.is_empty()).then(|| trimmed.to_string())
                        }
                        Value::Number(value) => Some(value.to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            ),
            Value::String(value) => Some(
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;

    use super::super::super::domain::host::sample_host;
    use super::super::super::domain::source::LatestMetricSourceInfo;
    use super::super::super::domain::templating::render_host_metric_query;
    use super::*;

    #[tokio::test]
    async fn zabbix_alert_reads_share_the_host_mapping_endpoint() {
        let responses = || {
            vec![
                (
                    "problem.get",
                    serde_json::json!([{
                        "eventid":"1", "objectid":"2", "source":"0", "object":"0",
                        "name":"problem", "severity":"4", "clock":"1700000000"
                    }]),
                ),
                (
                    "trigger.get",
                    serde_json::json!([{"triggerid":"2","hosts":[{"hostid":"42"}]}]),
                ),
                (
                    "host.get",
                    serde_json::json!([{"hostid":"42","host":"db-01"}]),
                ),
            ]
        };
        let (endpoint_a, requests_a) = spawn_zabbix_rpc_mock(responses());
        let (_endpoint_b, requests_b) = spawn_zabbix_rpc_mock(responses());
        let source = test_source(endpoint_a, None, serde_json::json!({}));
        let client = reqwest::Client::new();
        let problems = fetch_active_alerts(&client, &source, AlertProvider::Zabbix)
            .await
            .unwrap();
        assert_eq!(problems[0]["objectid"], "2");
        let triggers = fetch_zabbix_trigger_hosts(&client, &source, &["2".to_string()])
            .await
            .unwrap();
        assert_eq!(triggers["2"], vec!["42"]);
        let host = sample_host();
        let mapped = resolve_zabbix_host_ids(&client, &source, std::slice::from_ref(&host))
            .await
            .unwrap();
        assert_eq!(mapped[&host.host_id].as_deref(), Ok("42"));
        let methods = requests_a
            .lock()
            .unwrap()
            .iter()
            .map(|(method, _)| method.clone())
            .collect::<Vec<_>>();
        assert_eq!(methods, vec!["problem.get", "trigger.get", "host.get"]);
        assert!(requests_b.lock().unwrap().is_empty());
    }

    #[test]
    fn zabbix_trigger_batch_refuses_incomplete_or_foreign_results() {
        let requested = vec!["1".to_string(), "2".to_string()];
        let mut result = HashMap::new();
        let incomplete = serde_json::json!([{"triggerid":"1","hosts":[{"hostid":"10"}]}]);
        assert!(merge_zabbix_trigger_batch(&requested, &incomplete, &mut result).is_err());
        let mut result = HashMap::new();
        let foreign = serde_json::json!([{"triggerid":"3","hosts":[{"hostid":"10"}]}]);
        assert!(merge_zabbix_trigger_batch(&requested, &foreign, &mut result).is_err());
        let mut result = HashMap::new();
        let malformed = serde_json::json!([{"triggerid":"1"},{"triggerid":"2","hosts":[]}]);
        assert!(merge_zabbix_trigger_batch(&requested, &malformed, &mut result).is_err());
        let mut result = HashMap::new();
        let complete = serde_json::json!([
            {"triggerid":"1","hosts":[{"hostid":"10"}]},
            {"triggerid":"2","hosts":[{"hostid":"10"},{"hostid":"11"}]}
        ]);
        merge_zabbix_trigger_batch(&requested, &complete, &mut result).unwrap();
        assert_eq!(result["1"], vec!["10"]);
        assert_eq!(result["2"], vec!["10", "11"]);
    }

    fn test_source(
        query_url: String,
        token: Option<&str>,
        options: Value,
    ) -> ResolvedMetricQuerySource {
        ResolvedMetricQuerySource {
            source_type: "zabbix".to_string(),
            info: LatestMetricSourceInfo {
                name: Some("Test provider".to_string()),
                source_type: Some("zabbix".to_string()),
                configured_from: "test".to_string(),
                query_url: query_url.clone(),
                credential_ref: None,
            },
            query_url,
            token: token.map(str::to_string),
            query_source_id: None,
            timeout_ms: 5000,
            options,
            pinned_resolution: None,
        }
    }
    #[test]
    fn prometheus_request_preserves_existing_pairs_and_encodes_the_query() {
        let query = "rate(node_cpu_seconds_total{instance=\"db-01:9100\"}[5m])";
        let url = prometheus_query_url("https://metrics.example/api/v1/query?tenant=core", query)
            .expect("valid Prometheus URL");

        assert_eq!(url.path(), "/api/v1/query");
        assert_eq!(
            url.query_pairs().collect::<Vec<_>>(),
            vec![
                ("tenant".into(), "core".into()),
                ("query".into(), query.into())
            ]
        );
        assert_eq!(
            trimmed_token(Some("  prometheus-token\t")),
            Some("prometheus-token")
        );
        assert_eq!(trimmed_token(Some(" \t ")), None);
    }

    #[test]
    fn prometheus_non_success_status_is_reported_instead_of_returning_its_json() {
        let body = serde_json::to_vec(
            &serde_json::json!({ "status": "error", "error": "storage unavailable" }),
        )
        .unwrap();

        let error =
            decode_provider_json_response(StatusCode::SERVICE_UNAVAILABLE, &body, "query endpoint")
                .expect_err("HTTP failure must not be returned as metric data");

        assert_eq!(
            error,
            "query endpoint returned HTTP 503 Service Unavailable"
        );
    }

    #[test]
    fn provider_response_rejects_malformed_json_even_when_http_succeeds() {
        let error = decode_provider_json_response(
            StatusCode::OK,
            br#"{"status":"success","data":]"#,
            "query endpoint",
        )
        .expect_err("malformed provider JSON must not escape as metric data");

        assert!(!error.is_empty());
    }

    #[test]
    fn concurrent_prometheus_url_builds_keep_each_query_isolated() {
        let handles = (0..16)
            .map(|index| {
                std::thread::spawn(move || {
                    let query = format!("up{{shard=\"{index}\"}}");
                    let url = prometheus_query_url(
                        "https://metrics.example/api/v1/query?tenant=core",
                        &query,
                    )
                    .expect("valid Prometheus URL");
                    (query, url)
                })
            })
            .collect::<Vec<_>>();

        for handle in handles {
            let (query, url) = handle.join().expect("the URL builder thread");
            assert_eq!(
                url.query_pairs().collect::<Vec<_>>(),
                vec![
                    ("tenant".into(), "core".into()),
                    ("query".into(), query.into())
                ]
            );
        }
    }

    /// One-shot HTTP/1.1 server on loopback returning a fixed JSON body, so the
    /// live fetch path can be exercised without a real provider.
    fn spawn_prometheus_query_body(body: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request);
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://{addr}/api/v1/query")
    }

    #[tokio::test]
    async fn per_host_templated_descriptor_passes_through_the_live_fetch() {
        // Caller-wiring guard: the boundary receives the descriptor template
        // separately from the rendered query and must decide list capability
        // from the template. A rendered templated query looks fleet-capable, so
        // scoping it by the correlation label would drop the only series (it
        // carries `piping_host_name`, not `piping_host_id`).
        let body = r#"{"status":"success","data":{"resultType":"vector","result":[{"metric":{"__name__":"node_load1","piping_host_name":"k8s-01.fsn1.de.piping.space","job":"node"},"value":[1700000000.0,"0.42"]}]}}"#;
        let query_url = spawn_prometheus_query_body(body);
        let source = ResolvedMetricQuerySource {
            source_type: "prometheus".to_string(),
            info: LatestMetricSourceInfo {
                name: Some("Test provider".to_string()),
                source_type: Some("prometheus".to_string()),
                configured_from: "test".to_string(),
                query_url: query_url.clone(),
                credential_ref: None,
            },
            query_url,
            token: None,
            query_source_id: None,
            timeout_ms: 5000,
            options: serde_json::json!({}),
            pinned_resolution: None,
        };
        let mut host = sample_host();
        host.host_name = "k8s-01.fsn1.de.piping.space".to_string();
        let descriptor_query = "node_load1{piping_host_name=\"$host\",job=\"node\"}";
        let executed_query = render_host_metric_query(descriptor_query, &host);
        let client = metric_query_http_client(None).expect("client");

        let value = fetch_latest_prometheus_metric_for_host(
            &client,
            &source,
            &executed_query,
            descriptor_query,
            Some(&host),
        )
        .await
        .expect("fetch");

        assert_eq!(value["data"]["result"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            value["data"]["result"][0]["metric"]["piping_host_name"],
            serde_json::json!("k8s-01.fsn1.de.piping.space")
        );
    }

    #[test]
    fn alertmanager_url_selects_only_active_unsuppressed_alerts() {
        assert_eq!(
            active_alert_request_url(
                AlertProvider::Alertmanager,
                "https://alerts.example/alertmanager/"
            )
            .expect("valid alert URL")
            .as_str(),
            "https://alerts.example/alertmanager/api/v2/alerts?active=true&silenced=false&inhibited=false" // allow: canonical-vocab
        );
    }

    #[test]
    fn zabbix_default_auth_uses_bearer_without_leaking_into_the_payload() {
        let source = test_source(
            "https://zabbix.example/api_jsonrpc.php".to_string(),
            Some(" api-token "),
            Value::Null,
        );

        let parts = zabbix_request_parts(&source, "item.get", serde_json::json!({}));

        assert_eq!(parts.bearer_token.as_deref(), Some("api-token"));
        assert!(parts.payload.get("auth").is_none());
    }

    #[test]
    fn zabbix_json_rpc_error_wins_over_an_http_200_response() {
        let provider_error = serde_json::json!({
            "code": -32602,
            "message": "Invalid params",
            "data": "Unknown output field"
        });
        let body = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "error": provider_error,
            "id": 1
        }))
        .unwrap();

        let error = decode_zabbix_response(StatusCode::OK, &body)
            .expect_err("JSON-RPC error must not be treated as a successful empty result");

        assert_eq!(error, format!("Zabbix API error: {provider_error}"));
    }

    #[test]
    fn zabbix_http_failure_wins_over_a_result_body() {
        let body = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "result": [{ "eventid": "73" }],
            "id": 1
        }))
        .unwrap();

        let error =
            decode_zabbix_response(StatusCode::OK, &body).expect("the HTTP 200 result is valid");
        assert_eq!(error, serde_json::json!([{ "eventid": "73" }]));

        let error = decode_zabbix_response(StatusCode::BAD_GATEWAY, &body)
            .expect_err("HTTP failure must not return its JSON-RPC result");
        assert_eq!(error, "Zabbix API returned HTTP 502 Bad Gateway");
    }

    #[test]
    fn zabbix_response_without_result_is_rejected() {
        let error = decode_zabbix_response(StatusCode::OK, br#"{"jsonrpc":"2.0","id":1}"#)
            .expect_err("missing result must be explicit");

        assert_eq!(error, "Zabbix API response did not include result");
    }

    #[test]
    fn zabbix_host_lookup_keeps_group_scope_for_both_selector_fallbacks() {
        let source = test_source(
            "https://zabbix.example/api_jsonrpc.php".to_string(),
            None,
            serde_json::json!({ "zabbix_groupids": ["42", 7, " "] }),
        );
        let group_ids = json_string_array_option(&source.options, &["zabbix_groupids"]);
        let selectors = ["db-01".to_string()];

        assert_eq!(
            zabbix_host_lookup_params("host", &selectors, &group_ids, 2, false),
            serde_json::json!({
                "output": ["hostid", "host", "name"],
                "filter": { "host": ["db-01"] },
                "groupids": ["42", "7"],
                "limit": 2
            })
        );
        assert_eq!(
            zabbix_host_lookup_params("name", &selectors, &group_ids, 2, false),
            serde_json::json!({
                "output": ["hostid", "host", "name"],
                "filter": { "name": ["db-01"] },
                "groupids": ["42", "7"],
                "limit": 2
            })
        );
    }

    #[test]
    fn zabbix_item_key_lookup_is_host_scoped_and_monitored_by_default() {
        assert_eq!(
            zabbix_item_params(
                "zabbix_item_key",
                &["9001".to_string()],
                &["system.cpu.load[db-01]".to_string()],
                true,
                2,
            ),
            serde_json::json!({
                "output": ["itemid", "hostid", "name", "key_", "lastvalue", "lastclock", "value_type", "units", "status", "error", "state"],
                "hostids": ["9001"],
                "filter": { "key_": ["system.cpu.load[db-01]"] },
                "sortfield": "name",
                "limit": 2,
                "monitored": true
            })
        );
    }

    #[test]
    fn zabbix_itemid_lookup_is_host_scoped_and_can_include_unmonitored_items() {
        assert_eq!(
            zabbix_item_params(
                "zabbix_itemid",
                &["9001".to_string()],
                &["10264".to_string()],
                false,
                2,
            ),
            serde_json::json!({
                "output": ["itemid", "hostid", "name", "key_", "lastvalue", "lastclock", "value_type", "units", "status", "error", "state"],
                "hostids": ["9001"],
                "itemids": ["10264"],
                "limit": 2
            })
        );
    }

    #[test]
    fn zabbix_item_name_lookup_uses_search_and_names_the_missing_item() {
        assert_eq!(
            zabbix_item_params(
                "zabbix_item_name",
                &["2718".to_string()],
                &["CPU utilization on db-01".to_string()],
                true,
                2,
            ),
            serde_json::json!({
                "output": ["itemid", "hostid", "name", "key_", "lastvalue", "lastclock", "value_type", "units", "status", "error", "state"],
                "hostids": ["2718"],
                "searchByAny": true,
                "search": { "name": ["CPU utilization on db-01"] },
                "sortfield": "name",
                "limit": 2,
                "monitored": true
            })
        );

        let error = select_zabbix_item(
            &[],
            "2718",
            "zabbix_item_name",
            "CPU utilization on db-01",
            "db-01",
        )
        .expect_err("empty item.get result must identify the failed lookup");
        assert_eq!(
            error,
            "Zabbix item `CPU utilization on db-01` was not found for host `db-01`"
        );
    }

    #[test]
    fn zabbix_item_selection_rejects_ambiguity_and_malformed_rows() {
        let first = zabbix_item_row(
            "11",
            "9001",
            "CPU utilization on db-01",
            "system.cpu.load",
            "0.5",
            "1700000000",
        );
        let second = zabbix_item_row(
            "12",
            "9001",
            "CPU utilization duplicate",
            "system.cpu.load",
            "0.7",
            "1700000000",
        );

        let error = select_zabbix_item(
            &[first.clone(), second],
            "9001",
            "zabbix_item_key",
            "system.cpu.load",
            "db-01",
        )
        .expect_err("two matching items must not be resolved by position");
        assert_eq!(
            error,
            "Zabbix item `system.cpu.load` is ambiguous for host `db-01`: more than one item matched"
        );

        let mut without_identity = first;
        without_identity
            .as_object_mut()
            .expect("item row object")
            .remove("itemid");
        let error = select_zabbix_item(
            &[without_identity],
            "9001",
            "zabbix_item_key",
            "system.cpu.load",
            "db-01",
        )
        .expect_err("a row without an item identity cannot be attributed");
        assert_eq!(
            error,
            "Zabbix API response row has no valid `itemid` identity"
        );
    }

    /// Loopback JSON-RPC mock: records each `(method, params)` and answers with
    /// the canned `result` registered for that method. One connection per
    /// request, so a wrong request count is observable.
    fn spawn_zabbix_rpc_mock(
        responses: Vec<(&'static str, Value)>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>,
    ) {
        spawn_zabbix_rpc_mock_with(move |method, _params| {
            match responses.iter().find(|(name, _)| *name == method) {
                Some((_, result)) => {
                    serde_json::json!({ "jsonrpc": "2.0", "result": result, "id": 1 })
                }
                None => serde_json::json!({
                    "jsonrpc": "2.0",
                    "error": { "code": -32601, "message": "unexpected method" },
                    "id": 1
                }),
            }
        })
    }

    fn spawn_zabbix_rpc_mock_with(
        respond: impl Fn(&str, &Value) -> Value + Send + 'static,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>,
    ) {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = std::sync::Arc::clone(&recorded);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let Some(request) = read_zabbix_mock_request(&mut stream) else {
                    continue;
                };
                let method = request
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let params = request.get("params").cloned().unwrap_or(Value::Null);
                requests
                    .lock()
                    .expect("mock request log")
                    .push((method.clone(), params.clone()));
                let body =
                    serde_json::to_vec(&respond(&method, &params)).expect("mock response body");
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        (format!("http://{addr}/api_jsonrpc.php"), recorded)
    }

    /// Answer `item.get` with the documented Zabbix 7.0 `search` glue over the
    /// requested `hostids`: patterns in one field are joined with `AND`, or
    /// `OR` when `searchByAny` is set (`zbx_db_search`,
    /// `ui/include/db.inc.php`). Omitting the flag therefore loses items
    /// instead of merely changing the request body.
    fn spawn_zabbix_item_search_mock(
        hosts: Value,
        items: Vec<Value>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>,
    ) {
        spawn_zabbix_rpc_mock_with(move |method, params| match method {
            "host.get" => serde_json::json!({ "jsonrpc": "2.0", "result": hosts, "id": 1 }),
            "item.get" => {
                let host_ids = params
                    .get("hostids")
                    .and_then(Value::as_array)
                    .map(|ids| ids.iter().filter_map(Value::as_str).collect::<Vec<_>>())
                    .unwrap_or_default();
                let patterns = params
                    .pointer("/search/name")
                    .and_then(Value::as_array)
                    .map(|patterns| {
                        patterns
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_lowercase)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let search_any = params
                    .get("searchByAny")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let matched = items
                    .iter()
                    .filter(|item| {
                        let host_matches = item
                            .get("hostid")
                            .and_then(Value::as_str)
                            .is_some_and(|host_id| host_ids.contains(&host_id));
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_lowercase();
                        let hits = patterns
                            .iter()
                            .filter(|pattern| name.contains(*pattern))
                            .count();
                        let name_matches = patterns.is_empty()
                            || if search_any {
                                hits > 0
                            } else {
                                hits == patterns.len()
                            };
                        host_matches && name_matches
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                serde_json::json!({ "jsonrpc": "2.0", "result": matched, "id": 1 })
            }
            _ => serde_json::json!({
                "jsonrpc": "2.0",
                "error": { "code": -32601, "message": "unexpected method" },
                "id": 1
            }),
        })
    }

    fn read_zabbix_mock_request(stream: &mut std::net::TcpStream) -> Option<Value> {
        use std::io::Read;

        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break position;
            }
            if buffer.len() > 1 << 20 {
                return None;
            }
        };
        let headers = String::from_utf8_lossy(&buffer[..header_end]).to_ascii_lowercase();
        let content_length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let body_start = header_end + 4;
        while buffer.len() < body_start + content_length {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        serde_json::from_slice(&buffer[body_start..body_start + content_length]).ok()
    }

    fn zabbix_descriptor(query_type: &str, query: &str) -> MonitoringMetricDescriptor {
        MonitoringMetricDescriptor {
            name: "CPU load".to_string(),
            query: query.to_string(),
            source_type: Some("zabbix".to_string()),
            query_type: Some(query_type.to_string()),
            ..MonitoringMetricDescriptor::default()
        }
    }

    fn zabbix_item_row(
        itemid: &str,
        hostid: &str,
        name: &str,
        key: &str,
        lastvalue: &str,
        lastclock: &str,
    ) -> Value {
        serde_json::json!({
            "itemid": itemid,
            "hostid": hostid,
            "name": name,
            "key_": key,
            "lastvalue": lastvalue,
            "lastclock": lastclock,
            "value_type": "0",
            "units": "",
            "status": "0",
            "error": "",
            "state": "0"
        })
    }

    fn recent_clock() -> String {
        (chrono::Utc::now().timestamp() - 5).to_string()
    }

    fn host_named(name: &str) -> DiscoveryHost {
        let mut host = sample_host();
        host.host_id = Uuid::new_v4();
        host.host_name = name.to_string();
        host.host_address = format!("10.0.0.{}", name.len());
        host
    }

    #[tokio::test]
    async fn zabbix_itemid_never_attributes_a_foreign_host_item() {
        // Regression: `item.get` used to be issued with `itemids` only and the
        // first row was returned unconditionally, so an item id belonging to
        // another Zabbix host was attributed to the requested host. The foreign
        // value is fresh, so only the attribution check can reject it.
        let clock = recent_clock();
        let (url, requests) = spawn_zabbix_rpc_mock(vec![
            (
                "host.get",
                serde_json::json!([{ "hostid": "9001", "host": "db-01", "name": "db-01" }]),
            ),
            (
                "item.get",
                serde_json::json!([zabbix_item_row(
                    "10264",
                    "9002",
                    "CPU load",
                    "system.cpu.load",
                    "0.5",
                    &clock
                )]),
            ),
        ]);
        let source = test_source(url, None, serde_json::json!({}));
        let descriptor = zabbix_descriptor("zabbix_itemid", "10264");
        let client = metric_query_http_client(None).expect("client");

        let error = fetch_latest_zabbix_metric(&client, &source, &descriptor, &sample_host())
            .await
            .expect_err("a foreign host item must not be reported as this host's metric");

        assert_eq!(
            error,
            "Zabbix item `10264` belongs to Zabbix host `9002` and cannot be read for host `db-01`"
        );

        let requests = requests.lock().expect("mock request log");
        let (_, params) = requests
            .iter()
            .find(|(method, _)| method == "item.get")
            .expect("the item lookup was issued");
        assert_eq!(params["hostids"], serde_json::json!(["9001"]));
        assert_eq!(params["itemids"], serde_json::json!(["10264"]));
    }

    #[tokio::test]
    async fn zabbix_host_lookup_fails_closed_on_an_ambiguous_host() {
        let (url, requests) = spawn_zabbix_rpc_mock(vec![(
            "host.get",
            serde_json::json!([
                { "hostid": "9001", "host": "db-01", "name": "db-01" },
                { "hostid": "9002", "host": "db-01", "name": "db-01" }
            ]),
        )]);
        let source = test_source(url, None, serde_json::json!({}));
        let descriptor = zabbix_descriptor("zabbix_item_key", "system.cpu.load");
        let client = metric_query_http_client(None).expect("client");

        let error = fetch_latest_zabbix_metric(&client, &source, &descriptor, &sample_host())
            .await
            .expect_err("two matching hosts must not be resolved by position");
        assert_eq!(
            error,
            "Zabbix host `db-01` is ambiguous: more than one host matched"
        );

        let requests = requests.lock().expect("mock request log");
        assert_eq!(
            requests.len(),
            1,
            "an ambiguous host must stop before the item lookup"
        );
        assert_eq!(requests[0].1["limit"], serde_json::json!(2));
    }

    #[tokio::test]
    async fn zabbix_instant_read_returns_the_fresh_numeric_envelope() {
        let clock = recent_clock();
        let (url, requests) = spawn_zabbix_rpc_mock(vec![
            (
                "host.get",
                serde_json::json!([{ "hostid": "9001", "host": "db-01", "name": "db-01" }]),
            ),
            (
                "item.get",
                serde_json::json!([zabbix_item_row(
                    "10264",
                    "9001",
                    "CPU load db-01",
                    "system.cpu.load[db-01]",
                    "0.42",
                    &clock
                )]),
            ),
        ]);
        let source = test_source(url, None, serde_json::json!({ "max_age_seconds": 300 }));
        let descriptor = zabbix_descriptor("zabbix_item_key", "system.cpu.load[$host]");
        let client = metric_query_http_client(None).expect("client");

        let (envelope, executed_query) =
            fetch_latest_zabbix_metric(&client, &source, &descriptor, &sample_host())
                .await
                .expect("a fresh numeric item resolves");

        assert_eq!(executed_query, "system.cpu.load[db-01]");
        assert_eq!(envelope["value"], serde_json::json!("0.42"));
        assert_eq!(envelope["clock"], serde_json::json!(clock));
        assert_eq!(envelope["host"]["zabbix_hostid"], serde_json::json!("9001"));
        assert_eq!(requests.lock().expect("mock request log").len(), 2);
    }

    #[test]
    fn zabbix_current_value_enforces_the_freshness_and_descriptor_contract() {
        let now = 1_700_000_000;
        let item = |value_type: &str, lastvalue: Value, lastclock: &str| {
            serde_json::json!({
                "value_type": value_type,
                "lastvalue": lastvalue,
                "lastclock": lastclock
            })
        };
        let validate =
            |kind: ZabbixCurrentValueKind, value_type: &str, lastvalue: Value, lastclock: &str| {
                zabbix_current_value(
                    &item(value_type, lastvalue, lastclock),
                    kind,
                    "db-01",
                    "system.cpu.load",
                    300,
                    now,
                )
            };
        let numeric = ZabbixCurrentValueKind::Numeric;
        let text = ZabbixCurrentValueKind::Text;

        assert_eq!(
            validate(numeric, "0", serde_json::json!("0.5"), "1699999900"),
            Ok(("0.5".to_string(), "1699999900".to_string()))
        );
        assert_eq!(
            validate(numeric, "3", serde_json::json!(7), "1699999900"),
            Ok(("7".to_string(), "1699999900".to_string()))
        );
        assert_eq!(
            validate(numeric, "0", serde_json::json!("1"), "1699999701"),
            Ok(("1".to_string(), "1699999701".to_string())),
            "one second inside the freshness window is still current"
        );
        assert_eq!(
            validate(numeric, "0", serde_json::json!("1"), "1699999700"),
            Err(
                "Zabbix item `system.cpu.load` for host `db-01` current value is outside the 300-second freshness window"
                    .to_string()
            ),
            "the poller expires at observed_at + ttl == now, so equality is expired"
        );
        assert_eq!(
            validate(numeric, "1", serde_json::json!("x"), "1699999900"),
            Err(
                "Zabbix item `system.cpu.load` for host `db-01` has unsupported value type `1`"
                    .to_string()
            )
        );
        assert_eq!(
            validate(numeric, "0", serde_json::json!("NaN"), "1699999900"),
            Err(
                "Zabbix item `system.cpu.load` for host `db-01` returned a non-numeric current value"
                    .to_string()
            )
        );
        assert_eq!(
            validate(numeric, "0", Value::Null, "1699999900"),
            Err("Zabbix item `system.cpu.load` for host `db-01` has no current value".to_string())
        );

        // An explicit text/log descriptor keeps a textual Zabbix item instead
        // of failing it as non-numeric.
        assert_eq!(
            validate(text, "2", serde_json::json!("log line"), "1699999900"),
            Ok(("log line".to_string(), "1699999900".to_string()))
        );
        assert_eq!(
            validate(text, "4", serde_json::json!(""), "1699999900"),
            Ok((String::new(), "1699999900".to_string()))
        );
        assert_eq!(
            validate(text, "0", serde_json::json!("0.5"), "1699999900"),
            Ok(("0.5".to_string(), "1699999900".to_string()))
        );
        assert!(
            validate(
                text,
                "4",
                serde_json::json!("x".repeat(ZABBIX_TEXT_VALUE_MAX_BYTES)),
                "1699999900"
            )
            .is_ok(),
            "a value at the text bound is accepted"
        );
        assert_eq!(
            validate(
                text,
                "4",
                serde_json::json!("x".repeat(ZABBIX_TEXT_VALUE_MAX_BYTES + 1)),
                "1699999900"
            ),
            Err(format!(
                "Zabbix item `system.cpu.load` for host `db-01` returned a current value longer than {ZABBIX_TEXT_VALUE_MAX_BYTES} bytes"
            ))
        );
        assert_eq!(
            validate(text, "5", serde_json::json!("binary"), "1699999900"),
            Err(
                "Zabbix item `system.cpu.load` for host `db-01` has unsupported value type `5`"
                    .to_string()
            )
        );

        // A not-supported Zabbix item is not a current value, whatever the
        // descriptor says.
        let unsupported_state = serde_json::json!({
            "value_type": "0",
            "lastvalue": "1",
            "lastclock": "1699999900",
            "state": "1"
        });
        assert_eq!(
            zabbix_current_value(
                &unsupported_state,
                numeric,
                "db-01",
                "system.cpu.load",
                300,
                now
            ),
            Err(
                "Zabbix item `system.cpu.load` for host `db-01` is in an unsupported state `1`"
                    .to_string()
            )
        );

        assert_eq!(
            validate(numeric, "0", serde_json::json!("1"), "0"),
            Err(
                "Zabbix item `system.cpu.load` for host `db-01` has no valid `lastclock`"
                    .to_string()
            )
        );
        assert_eq!(
            validate(numeric, "0", serde_json::json!("1"), "1700000001"),
            Err(
                "Zabbix item `system.cpu.load` for host `db-01` reports a `lastclock` in the future"
                    .to_string()
            )
        );
        assert_eq!(
            validate(numeric, "0", serde_json::json!("1"), "1699999699"),
            Err(
                "Zabbix item `system.cpu.load` for host `db-01` current value is outside the 300-second freshness window"
                    .to_string()
            )
        );
    }

    #[tokio::test]
    async fn zabbix_explicit_hostid_must_render_to_a_zabbix_host_id() {
        assert_eq!(
            zabbix_explicit_host_id("10084", "db-01").as_deref(),
            Ok("10084")
        );
        assert_eq!(
            zabbix_explicit_host_id("db-01", "db-01"),
            Err(
                "Zabbix hostid `db-01` configured for host `db-01` is not a valid Zabbix host ID"
                    .to_string()
            )
        );

        // `$host_id` renders the Piping UUID, which is not a Zabbix identity.
        // The read must fail before any provider call.
        let source = test_source(
            "http://127.0.0.1:9/api_jsonrpc.php".to_string(),
            None,
            serde_json::json!({ "zabbix_hostid": "$host_id" }),
        );
        let client = metric_query_http_client(None).expect("client");
        let error = fetch_latest_zabbix_metric(
            &client,
            &source,
            &zabbix_descriptor("zabbix_item_key", "system.cpu.load"),
            &sample_host(),
        )
        .await
        .expect_err("a Piping UUID cannot identify a Zabbix host");
        assert!(
            error.contains("is not a valid Zabbix host ID"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn zabbix_batch_attributes_items_per_host_and_batches_rpcs() {
        let clock = recent_clock();
        let (url, requests) = spawn_zabbix_rpc_mock(vec![
            (
                "host.get",
                serde_json::json!([
                    { "hostid": "9001", "host": "db-01", "name": "db-01" },
                    { "hostid": "9002", "host": "db-02", "name": "db-02" }
                ]),
            ),
            (
                "item.get",
                serde_json::json!([
                    zabbix_item_row(
                        "101",
                        "9001",
                        "CPU load db-01",
                        "system.cpu.load[db-01]",
                        "0.5",
                        &clock
                    ),
                    zabbix_item_row(
                        "102",
                        "9002",
                        "CPU load db-02",
                        "system.cpu.load[db-02]",
                        "1.5",
                        &clock
                    )
                ]),
            ),
        ]);
        let source = test_source(url, None, serde_json::json!({}));
        let descriptor = zabbix_descriptor("zabbix_item_key", "system.cpu.load[$host]");
        let hosts = vec![sample_host(), host_named("db-02")];
        let client = metric_query_http_client(None).expect("client");

        let results = fetch_latest_zabbix_metrics(&client, &source, &descriptor, &hosts)
            .await
            .expect("batch resolution");

        assert_eq!(results.len(), 2);
        let (first_envelope, first_query) =
            results[&hosts[0].host_id].as_ref().expect("db-01 value");
        assert_eq!(first_query, "system.cpu.load[db-01]");
        assert_eq!(
            first_envelope["host"]["zabbix_hostid"],
            serde_json::json!("9001")
        );
        assert_eq!(first_envelope["value"], serde_json::json!("0.5"));
        let (second_envelope, second_query) =
            results[&hosts[1].host_id].as_ref().expect("db-02 value");
        assert_eq!(second_query, "system.cpu.load[db-02]");
        assert_eq!(
            second_envelope["host"]["zabbix_hostid"],
            serde_json::json!("9002")
        );
        assert_eq!(second_envelope["value"], serde_json::json!("1.5"));

        let requests = requests.lock().expect("mock request log");
        let methods = requests
            .iter()
            .map(|(method, _)| method.as_str())
            .collect::<Vec<_>>();
        assert_eq!(methods, vec!["host.get", "item.get"]);
        let (_, item_params) = &requests[1];
        assert_eq!(item_params["hostids"], serde_json::json!(["9001", "9002"]));
        assert_eq!(
            item_params["filter"],
            serde_json::json!({
                "key_": ["system.cpu.load[db-01]", "system.cpu.load[db-02]"]
            })
        );
        assert!(item_params.get("search").is_none());
        assert_eq!(item_params["limit"], serde_json::json!(5));
        assert_eq!(item_params["monitored"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn zabbix_batch_reports_per_host_ambiguity_and_missing_items() {
        let clock = recent_clock();
        let (url, requests) = spawn_zabbix_rpc_mock(vec![
            (
                "host.get",
                serde_json::json!([
                    { "hostid": "9001", "host": "db-01", "name": "db-01" },
                    { "hostid": "9002", "host": "db-02", "name": "db-02" },
                    { "hostid": "9003", "host": "db-03", "name": "db-03" }
                ]),
            ),
            (
                "item.get",
                serde_json::json!([
                    zabbix_item_row(
                        "101",
                        "9001",
                        "first",
                        "system.cpu.load[db-01]",
                        "0.5",
                        &clock
                    ),
                    zabbix_item_row(
                        "102",
                        "9001",
                        "second",
                        "system.cpu.load[db-01]",
                        "0.6",
                        &clock
                    ),
                    zabbix_item_row(
                        "103",
                        "9003",
                        "only",
                        "system.cpu.load[db-03]",
                        "1.0",
                        &clock
                    )
                ]),
            ),
        ]);
        let source = test_source(url, None, serde_json::json!({}));
        let descriptor = zabbix_descriptor("zabbix_item_key", "system.cpu.load[$host]");
        let hosts = vec![sample_host(), host_named("db-02"), host_named("db-03")];
        let client = metric_query_http_client(None).expect("client");

        let results = fetch_latest_zabbix_metrics(&client, &source, &descriptor, &hosts)
            .await
            .expect("the batch itself completes");

        assert_eq!(results.len(), 3);
        assert_eq!(
            results[&hosts[0].host_id]
                .as_ref()
                .err()
                .map(String::as_str),
            Some(
                "Zabbix item `system.cpu.load[db-01]` is ambiguous for host `db-01`: more than one item matched"
            )
        );
        assert_eq!(
            results[&hosts[1].host_id]
                .as_ref()
                .err()
                .map(String::as_str),
            Some("Zabbix item `system.cpu.load[db-02]` was not found for host `db-02`")
        );
        assert_eq!(
            results[&hosts[2].host_id].as_ref().expect("db-03 value").0["value"],
            serde_json::json!("1.0")
        );
        assert_eq!(
            requests
                .lock()
                .expect("mock request log")
                .iter()
                .filter(|(method, _)| method == "item.get")
                .count(),
            1,
            "one item.get covers the whole batch"
        );
    }

    #[tokio::test]
    async fn zabbix_batch_name_search_stays_host_scoped() {
        let clock = recent_clock();
        let (url, requests) = spawn_zabbix_rpc_mock(vec![
            (
                "host.get",
                serde_json::json!([
                    { "hostid": "9001", "host": "db-01", "name": "db-01" },
                    { "hostid": "9002", "host": "db-02", "name": "db-02" }
                ]),
            ),
            (
                "item.get",
                serde_json::json!([
                    zabbix_item_row(
                        "101",
                        "9001",
                        "CPU utilization db-01",
                        "system.cpu.util",
                        "10",
                        &clock
                    ),
                    zabbix_item_row(
                        "102",
                        "9002",
                        "CPU utilization db-02",
                        "system.cpu.util",
                        "20",
                        &clock
                    )
                ]),
            ),
        ]);
        let source = test_source(url, None, serde_json::json!({}));
        let descriptor = zabbix_descriptor("zabbix_item_name", "CPU utilization $host");
        let hosts = vec![sample_host(), host_named("db-02")];
        let client = metric_query_http_client(None).expect("client");

        let results = fetch_latest_zabbix_metrics(&client, &source, &descriptor, &hosts)
            .await
            .expect("batch name resolution");

        assert_eq!(
            results[&hosts[0].host_id].as_ref().expect("db-01").0["value"],
            serde_json::json!("10")
        );
        assert_eq!(
            results[&hosts[1].host_id].as_ref().expect("db-02").0["value"],
            serde_json::json!("20")
        );

        let requests = requests.lock().expect("mock request log");
        let (_, item_params) = requests
            .iter()
            .find(|(method, _)| method == "item.get")
            .expect("the item lookup was issued");
        assert_eq!(
            item_params["search"],
            serde_json::json!({
                "name": ["CPU utilization db-01", "CPU utilization db-02"]
            })
        );
        assert_eq!(item_params["searchByAny"], serde_json::json!(true));
        assert!(item_params.get("filter").is_none());
    }

    #[tokio::test]
    async fn zabbix_batch_name_search_matches_each_rendered_selector() {
        let clock = recent_clock();
        // The mock applies Zabbix's documented `search` glue, so both hosts
        // resolve only when the batched patterns are ORed (`searchByAny`).
        let (url, requests) = spawn_zabbix_item_search_mock(
            serde_json::json!([
                { "hostid": "9001", "host": "db-01", "name": "db-01" },
                { "hostid": "9002", "host": "db-02", "name": "db-02" }
            ]),
            vec![
                zabbix_item_row(
                    "101",
                    "9001",
                    "CPU utilization db-01",
                    "system.cpu.util",
                    "10",
                    &clock,
                ),
                zabbix_item_row(
                    "102",
                    "9002",
                    "CPU utilization db-02",
                    "system.cpu.util",
                    "20",
                    &clock,
                ),
            ],
        );
        let source = test_source(url, None, serde_json::json!({}));
        let descriptor = zabbix_descriptor("zabbix_item_name", "CPU utilization $host");
        let hosts = vec![sample_host(), host_named("db-02")];
        let client = metric_query_http_client(None).expect("client");

        let results = fetch_latest_zabbix_metrics(&client, &source, &descriptor, &hosts)
            .await
            .expect("batch name resolution");

        let (first_envelope, first_query) =
            results[&hosts[0].host_id].as_ref().expect("db-01 resolves");
        assert_eq!(first_query, "CPU utilization db-01");
        assert_eq!(first_envelope["value"], serde_json::json!("10"));
        let (second_envelope, second_query) =
            results[&hosts[1].host_id].as_ref().expect("db-02 resolves");
        assert_eq!(second_query, "CPU utilization db-02");
        assert_eq!(second_envelope["value"], serde_json::json!("20"));

        let requests = requests.lock().expect("mock request log");
        let (_, item_params) = requests
            .iter()
            .find(|(method, _)| method == "item.get")
            .expect("the item lookup was issued");
        assert_eq!(item_params["searchByAny"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn zabbix_batch_rejects_a_truncated_item_result() {
        let clock = recent_clock();
        let (url, _requests) = spawn_zabbix_rpc_mock(vec![
            (
                "host.get",
                serde_json::json!([{ "hostid": "9001", "host": "db-01", "name": "db-01" }]),
            ),
            (
                "item.get",
                serde_json::json!([
                    zabbix_item_row("101", "9001", "a", "system.cpu.load[a]", "0.5", &clock),
                    zabbix_item_row("102", "9001", "b", "system.cpu.load[b]", "0.5", &clock),
                    zabbix_item_row("103", "9001", "c", "system.cpu.load[c]", "0.5", &clock)
                ]),
            ),
        ]);
        let source = test_source(url, None, serde_json::json!({}));
        let descriptor = zabbix_descriptor("zabbix_item_key", "system.cpu.load");
        let client = metric_query_http_client(None).expect("client");

        let error = fetch_latest_zabbix_metrics(&client, &source, &descriptor, &[sample_host()])
            .await
            .expect_err("a result that hits the batch row limit must not be accepted");
        assert!(
            error.contains("truncated at the 3-row batch limit"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn zabbix_batch_rejects_more_than_the_host_limit() {
        let hosts = (0..=ZABBIX_BATCH_HOST_LIMIT)
            .map(|index| host_named(&format!("db-{index}")))
            .collect::<Vec<_>>();
        let source = test_source(
            "http://127.0.0.1:9/api_jsonrpc.php".to_string(),
            None,
            serde_json::json!({}),
        );
        let client = metric_query_http_client(None).expect("client");

        let error = fetch_latest_zabbix_metrics(
            &client,
            &source,
            &zabbix_descriptor("zabbix_item_key", "system.cpu.load"),
            &hosts,
        )
        .await
        .expect_err("an oversized batch must be rejected before any provider call");
        assert_eq!(
            error,
            "Zabbix batch metric resolution accepts at most 100 hosts per request, got 101"
        );
    }

    #[tokio::test]
    async fn zabbix_host_address_match_uses_interface_ip_not_names() {
        let clock = recent_clock();
        // Both rows share the technical and visible name; only the interface
        // address decides which Zabbix host is this Piping host.
        let (url, requests) = spawn_zabbix_rpc_mock(vec![
            (
                "host.get",
                serde_json::json!([
                    {
                        "hostid": "9001",
                        "host": "db-01",
                        "name": "db-01",
                        "interfaces": [{ "ip": "10.0.0.10" }]
                    },
                    {
                        "hostid": "9002",
                        "host": "db-01",
                        "name": "db-01",
                        "interfaces": [{ "ip": "10.0.0.99" }]
                    }
                ]),
            ),
            (
                "item.get",
                serde_json::json!([zabbix_item_row(
                    "101",
                    "9001",
                    "CPU load db-01",
                    "system.cpu.load",
                    "0.5",
                    &clock
                )]),
            ),
        ]);
        let source = test_source(
            url,
            None,
            serde_json::json!({ "host_match": "host_address" }),
        );
        let descriptor = zabbix_descriptor("zabbix_item_key", "system.cpu.load");
        let client = metric_query_http_client(None).expect("client");

        let (envelope, _) =
            fetch_latest_zabbix_metric(&client, &source, &descriptor, &sample_host())
                .await
                .expect("the interface address decides the host");

        assert_eq!(envelope["host"]["zabbix_hostid"], serde_json::json!("9001"));
        let requests = requests.lock().expect("mock request log");
        let (_, host_params) = &requests[0];
        assert_eq!(
            host_params["filter"],
            serde_json::json!({ "ip": ["10.0.0.10"] })
        );
        assert_eq!(host_params["selectInterfaces"], serde_json::json!(["ip"]));
        assert!(
            host_params["filter"].get("host").is_none(),
            "an address match must not filter on technical names"
        );

        // A returned host that owns a different interface address is not this
        // host, even when the name matches exactly.
        let (url, requests) = spawn_zabbix_rpc_mock(vec![(
            "host.get",
            serde_json::json!([{
                "hostid": "9002",
                "host": "db-01",
                "name": "db-01",
                "interfaces": [{ "ip": "10.0.0.99" }]
            }]),
        )]);
        let source = test_source(
            url,
            None,
            serde_json::json!({ "host_match": "host_address" }),
        );
        let error = fetch_latest_zabbix_metric(&client, &source, &descriptor, &sample_host())
            .await
            .expect_err("a name match without the interface address must not be attributed");
        assert_eq!(error, "Zabbix host `10.0.0.10` was not found");
        assert_eq!(
            requests.lock().expect("mock request log").len(),
            1,
            "an address match has no name fallback"
        );
    }

    #[test]
    fn zabbix_host_selector_uses_assignment_options() {
        let source = ResolvedMetricQuerySource {
            source_type: "zabbix".to_string(),
            query_url: "https://zabbix.example/api_jsonrpc.php".to_string(),
            token: Some("token".to_string()),
            info: LatestMetricSourceInfo {
                name: Some("Zabbix".to_string()),
                source_type: Some("zabbix".to_string()),
                configured_from: "monitoring_domain".to_string(),
                query_url: "https://zabbix.example/api_jsonrpc.php".to_string(),
                credential_ref: Some("secret://id".to_string()),
            },
            query_source_id: None,
            timeout_ms: 5000,
            options: serde_json::json!({
                "host_match": "host_address",
                "zabbix_groupids": ["42"]
            }),
            pinned_resolution: None,
        };

        assert_eq!(zabbix_host_selector(&source, &sample_host()), "10.0.0.10");
        assert_eq!(
            json_string_array_option(&source.options, &["zabbix_groupids"]),
            vec!["42".to_string()]
        );
    }

    #[tokio::test]
    async fn zabbix_rpc_rejects_a_non_bearer_auth_mode() {
        let source = test_source(
            "https://zabbix.example/api_jsonrpc.php".to_string(),
            Some("token"),
            serde_json::json!({ "auth_mode": "auth_param" }),
        );
        let client = metric_query_http_client(None).expect("client");
        let error = zabbix_rpc(&client, &source, "apiinfo.version", serde_json::json!({}))
            .await
            .expect_err("legacy auth mode must fail closed");
        assert!(error.contains("not supported"), "{error}");
    }

    #[tokio::test]
    async fn zabbix_item_catalog_is_host_scoped_and_truthfully_bounded() {
        let items = (0..101)
            .map(|index| {
                serde_json::json!({
                    "itemid": format!("{}", 1000 + index),
                    "hostid": "42",
                    "name": format!("CPU item {index:03}"),
                    "key_": format!("system.cpu.{index}"),
                    "units": "%",
                    "value_type": "0",
                    "lastvalue": "must not be returned"
                })
            })
            .collect::<Vec<_>>();
        let (url, requests) = spawn_zabbix_item_search_mock(
            serde_json::json!([{"hostid": "42", "host": "db-01", "name": "db-01"}]),
            items,
        );
        let source = test_source(url, None, serde_json::json!({}));
        let client = metric_query_http_client(None).expect("client");
        let catalog = list_zabbix_metric_items(&client, &source, &sample_host(), "cpu")
            .await
            .expect("catalog");

        assert_eq!(catalog.items.len(), 100);
        assert!(catalog.has_more);
        assert!(
            catalog
                .items
                .iter()
                .all(|item: &ZabbixMetricItem| item.itemid != "1100")
        );
        assert_eq!(catalog.items[0].name, "CPU item 000");
        let requests = requests.lock().expect("mock request log");
        let (_, params) = requests
            .iter()
            .find(|(method, _)| method == "item.get")
            .expect("item.get recorded");
        assert_eq!(params["hostids"], serde_json::json!(["42"]));
        assert_eq!(params["searchByAny"], serde_json::json!(true));
        assert_eq!(params["limit"], serde_json::json!(101));
        assert_eq!(
            params["output"],
            serde_json::json!(["itemid", "hostid", "name", "key_", "units", "value_type"])
        );
    }

    #[tokio::test]
    async fn zabbix_managed_binding_uses_hostid_and_fails_closed_when_pending_or_retired() {
        let source_id = Uuid::new_v4();
        let mut source = test_source(
            "https://zabbix.example/api_jsonrpc.php".to_string(),
            Some("token"),
            serde_json::json!({}),
        );
        source.query_source_id = Some(source_id);
        let client = metric_query_http_client(None).expect("client");

        for (hostid, retired, expected) in [
            (None, false, "has no hostid yet"),
            (Some("42"), true, "is retired"),
        ] {
            let (url, requests) = spawn_zabbix_rpc_mock(vec![]);
            let mut host = sample_host();
            host.monitoring.managed_bindings.push(ManagedHostBinding {
                query_source_id: source_id,
                binding_id: Uuid::new_v4(),
                zabbix_hostid: hostid.map(str::to_string),
                state: if retired { "retired" } else { "active" }.to_string(),
                retired,
            });
            let mut probe = source.clone();
            probe.query_url = url;
            let error = resolve_zabbix_host_id(&client, &probe, &host)
                .await
                .expect_err("managed identity must fail closed");
            assert!(error.contains(expected), "{error}");
            assert!(
                requests.lock().expect("mock request log").is_empty(),
                "managed identity must not issue a name lookup"
            );
        }

        let (url, requests) = spawn_zabbix_rpc_mock(vec![]);
        let mut host = sample_host();
        host.monitoring.managed_bindings.push(ManagedHostBinding {
            query_source_id: source_id,
            binding_id: Uuid::new_v4(),
            zabbix_hostid: Some("42".to_string()),
            state: "active".to_string(),
            retired: false,
        });
        let mut probe = source.clone();
        probe.query_url = url;
        let resolved = resolve_zabbix_host_id(&client, &probe, &host)
            .await
            .expect("stored hostid");
        assert_eq!(resolved, "42");
        assert!(requests.lock().expect("mock request log").is_empty());
    }

    #[tokio::test]
    async fn zabbix_batch_keeps_managed_hosts_out_of_name_resolution() {
        let source_id = Uuid::new_v4();
        let mut source = test_source(
            "https://zabbix.example/api_jsonrpc.php".to_string(),
            Some("token"),
            serde_json::json!({}),
        );
        source.query_source_id = Some(source_id);
        let client = metric_query_http_client(None).expect("client");
        let (url, requests) = spawn_zabbix_rpc_mock(vec![(
            "host.get",
            serde_json::json!([{"hostid": "43", "host": "db-02", "name": "db-02"}]),
        )]);
        source.query_url = url;

        let mut managed = sample_host();
        managed
            .monitoring
            .managed_bindings
            .push(ManagedHostBinding {
                query_source_id: source_id,
                binding_id: Uuid::new_v4(),
                zabbix_hostid: Some("42".to_string()),
                state: "active".to_string(),
                retired: false,
            });
        let mut unmanaged = managed.clone();
        unmanaged.host_id = Uuid::new_v4();
        unmanaged.host_name = "db-02".to_string();
        unmanaged.monitoring.managed_bindings.clear();

        let resolved = resolve_zabbix_host_ids(&client, &source, &[managed, unmanaged])
            .await
            .expect("batch resolution");
        assert_eq!(resolved.values().filter(|value| value.is_ok()).count(), 2);
        assert!(
            resolved
                .values()
                .any(|value| { value.as_ref().ok().map(String::as_str) == Some("42") })
        );
        assert!(
            resolved
                .values()
                .any(|value| { value.as_ref().ok().map(String::as_str) == Some("43") })
        );
        let requests = requests.lock().expect("mock request log");
        let host_gets: Vec<_> = requests
            .iter()
            .filter(|(method, _)| method == "host.get")
            .collect();
        assert_eq!(
            host_gets.len(),
            1,
            "one batch lookup for the unmanaged host"
        );
        assert_eq!(
            host_gets[0].1["filter"]["host"],
            serde_json::json!(["db-02"]),
            "the managed host must not appear in name resolution"
        );
    }

    #[tokio::test]
    async fn zabbix_item_catalog_rejects_a_foreign_host_row() {
        let (url, _requests) = spawn_zabbix_rpc_mock(vec![
            (
                "host.get",
                serde_json::json!([{"hostid": "42", "host": "db-01", "name": "db-01"}]),
            ),
            (
                "item.get",
                serde_json::json!([{
                    "itemid": "1",
                    "hostid": "99",
                    "name": "CPU",
                    "key_": "system.cpu",
                    "units": "",
                    "value_type": "0"
                }]),
            ),
        ]);
        let source = test_source(url, None, serde_json::json!({}));
        let client = metric_query_http_client(None).expect("client");
        let error = list_zabbix_metric_items(&client, &source, &sample_host(), "cpu")
            .await
            .expect_err("a foreign item row must fail closed");
        assert!(error.contains("belongs to host `99`"), "{error}");
    }
}
