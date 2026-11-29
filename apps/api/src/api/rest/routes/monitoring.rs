//! Monitoring REST routes: service discovery, exporters and assignments, metric queries and sets, host metrics, history, alert sources and quick start.
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::app::AppState;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::DiscoveryHostFilters;

mod helpers;
mod presets;
mod repository;

mod discovery;
mod discovery_cache;
mod discovery_report;

mod exporters;

mod access_profiles;
mod profiles;
mod static_targets;

pub use access_profiles::*;

mod query_sources;

mod alert_sources;

mod coverage;

mod metric_queries;

mod metric_sets;

mod host_metrics;

mod history;

mod host_selections;

mod quick_start;

mod provisioning;
mod target_rules;

pub use alert_sources::*;
pub use coverage::*;
pub use discovery::*;
pub(crate) use discovery_cache::DiscoverySnapshotCache;
pub use discovery_report::*;
pub use exporters::*;
pub use history::*;
pub use host_metrics::*;
pub use host_selections::*;
pub use metric_queries::*;
pub use metric_sets::*;
pub use profiles::*;
pub use provisioning::*;
pub use query_sources::*;
pub use quick_start::*;
pub use target_rules::*;
pub use static_targets::*;

pub(crate) use presets::preset_identities;

use crate::api::access_control_helpers::build_policy_evaluation_service;
use crate::api::connection_authz_attributes::connection_target_authz_attributes_for;
use crate::api::rest::routes::inventory::association_access::ensure_association_target_access;
use crate::contexts::config::domain::MonitoringSdLabelGroups;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::shared::request_context::RequestContext;

use piping_monitoring::application::{
    enrich_hosts_with_monitoring, fetch_discovery_hosts,
};
use piping_monitoring::domain::{
    DiscoveryHost, MonitoringMetricDescriptor, descriptor_query_type, descriptor_source_type,
    is_prometheus_compatible_source_type,
};
use piping_inventory_domain::secrets::domain::SECRET_KIND_NAMED;
use piping_inventory_domain::secrets::infrastructure::SecretRepository;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

fn deserialize_string_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<StringOrVec>::deserialize(deserializer)?;
    Ok(match value {
        Some(StringOrVec::One(item)) => vec![item],
        Some(StringOrVec::Many(items)) => items,
        None => Vec::new(),
    })
}

fn parse_repeated_query_params(raw_query: Option<String>) -> HashMap<String, Vec<String>> {
    let mut params = HashMap::<String, Vec<String>>::new();
    if let Some(raw_query) = raw_query {
        for (key, value) in url::form_urlencoded::parse(raw_query.as_bytes()) {
            params
                .entry(key.into_owned())
                .or_default()
                .push(value.into_owned());
        }
    }
    params
}

fn query_scalar(params: &HashMap<String, Vec<String>>, key: &str) -> Option<String> {
    params.get(key).and_then(|values| {
        values
            .iter()
            .rev()
            .find(|value| !value.trim().is_empty())
            .cloned()
    })
}

fn query_values(params: &HashMap<String, Vec<String>>, key: &str) -> Vec<String> {
    params.get(key).cloned().unwrap_or_default()
}

fn parse_optional_query_param<T>(
    params: &HashMap<String, Vec<String>>,
    key: &str,
) -> Result<Option<T>, AppError>
where
    T: FromStr,
{
    let Some(value) = query_scalar(params, key) else {
        return Ok(None);
    };
    value
        .parse::<T>()
        .map(Some)
        .map_err(|_| AppError::Validation(format!("Query parameter `{key}` has an invalid value")))
}

/// Parse a repeated UUID query parameter, preserving order and dropping
/// duplicates. Blank values are ignored; a malformed value is a validation
/// error rather than a silently skipped selection.
fn parse_repeated_uuid_query_param(
    params: &HashMap<String, Vec<String>>,
    key: &str,
) -> Result<Vec<Uuid>, AppError> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for raw in query_values(params, key) {
        let value = raw.trim();
        if value.is_empty() {
            continue;
        }
        let id = value.parse::<Uuid>().map_err(|_| {
            AppError::Validation(format!("Query parameter `{key}` has an invalid value"))
        })?;
        if seen.insert(id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum GroupByField {
    Kind,
    Site,
    Tenant,
    Role,
    Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetSource {
    Address,
    Name,
    Id,
    InterfaceAddresses,
    TunnelAddresses,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum GroupingMode {
    PerTarget,
    SingleGroup,
    ByFields,
}

async fn ensure_monitoring_read(
    state: &AppState,
    request_context: &RequestContext,
    target_uuid: Uuid,
) -> Result<(), AppError> {
    // Attribute-aware read authorization: the target's inventory
    // facets let attribute-constrained policies (site/role/tenant/...) scope
    // monitoring reads the same way they scope connects. No protocol — a
    // metrics read has no interactive protocol.
    let attributes = connection_target_authz_attributes_for(state, target_uuid, None).await?;
    let resource_id = connection_target_resource_id(target_uuid);
    build_policy_evaluation_service(state)
        .ensure_access_with_attributes(
            request_context,
            Action::Read,
            ResourceType::ConnectionTarget,
            Some(resource_id.as_str()),
            Some(attributes),
        )
        .await
}

async fn ensure_monitoring_config_read(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<(), AppError> {
    build_policy_evaluation_service(state)
        .ensure_access(
            request_context,
            Action::Read,
            ResourceType::Monitoring,
            None,
        )
        .await
}

fn connection_target_resource_id(host_id: Uuid) -> String {
    format!("connection_target:{host_id}")
}

async fn fetch_host_monitoring_config(
    state: &AppState,
    host_id: Uuid,
) -> Result<DiscoveryHost, AppError> {
    let filters = DiscoveryHostFilters {
        host_id: Some(host_id),
        fetch_limit: 1,
        ..DiscoveryHostFilters::host_only()
    };
    // Unfiltered: every caller of this per-target config lookup sits behind
    // `ensure_monitoring_read`, which already enforced `Read × CONNECTION_TARGET`
    // for this id with its resolved attributes.
    let hosts = fetch_discovery_hosts(&state.repositories.discovery, &filters, None).await?;
    let mut hosts =
        enrich_hosts_with_monitoring(&state.db_pool, &state.settings.monitoring, hosts).await?;
    let Some(host) = hosts.pop() else {
        return Err(AppError::NotFound("Host not found".to_string()));
    };

    Ok(host)
}

/// What a monitoring read asks the configured descriptors for.
///
/// Text selection exists for genuinely unpersisted descriptors and explicit
/// API use. Persistent ids are authoritative: a request that names them is
/// answered only by descriptors carrying that id, never by a query-text
/// fallback.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MetricDescriptorSelection<'a> {
    pub(crate) queries: &'a [String],
    pub(crate) metric_query_ids: &'a [Uuid],
    /// History requires the supplied query text to name the descriptor chosen
    /// by the persistent id. Latest permits additional, unambiguous text
    /// selections alongside the selected ids.
    pub(crate) require_selected_query_text: bool,
}

/// The structural fields that identify an unpersisted descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct MetricDescriptorFields {
    source_family: String,
    query_type: String,
    name: String,
    query: String,
    value_type: String,
}

/// One canonical metric identity.
///
/// A stored `metric_query_id` is the persistent owner of the identity. An
/// id-less descriptor is identified by provider family, query type, name, query
/// and value type, so two metrics that only share query text stay distinct while
/// the same metric projected into both the list and inspector views collapses.
/// Prometheus-compatible providers are one expression family.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum MetricDescriptorIdentity {
    Persistent(Uuid),
    Structural(MetricDescriptorFields),
}

fn metric_descriptor_identity(descriptor: &MonitoringMetricDescriptor) -> MetricDescriptorIdentity {
    if let Some(metric_query_id) = descriptor.metric_query_id {
        return MetricDescriptorIdentity::Persistent(metric_query_id);
    }
    let source_type = descriptor_source_type(descriptor);
    MetricDescriptorIdentity::Structural(MetricDescriptorFields {
        source_family: if is_prometheus_compatible_source_type(source_type) {
            "prometheus".to_string()
        } else {
            source_type.to_ascii_lowercase()
        },
        query_type: descriptor_query_type(descriptor).to_string(),
        name: descriptor.name.trim().to_string(),
        query: descriptor.query.clone(),
        value_type: descriptor
            .value_type
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| "auto".to_owned()),
    })
}

/// Text selection cannot choose between distinct metric identities.
const METRIC_QUERY_AMBIGUOUS_MESSAGE: &str =
    "Metric query text matches more than one configured metric; select it by `metric_query_id`";

fn select_latest_metric_descriptors(
    selection: MetricDescriptorSelection<'_>,
    descriptors: &[MonitoringMetricDescriptor],
    max_queries: usize,
    empty_message: &str,
    rejected_query_message: &str,
) -> Result<LatestMetricQueries, AppError> {
    let requested_queries = collect_metric_query_values(selection.queries);

    if descriptors.is_empty() {
        if requested_queries.is_empty() && selection.metric_query_ids.is_empty() {
            return Ok(LatestMetricQueries {
                descriptors: Vec::new(),
                message: Some(empty_message.to_string()),
            });
        }
        return Err(AppError::Validation(empty_message.to_string()));
    }

    // Canonical identity dedup keeps the same metric that a list and an
    // inspector projection both carry from being queried twice, without
    // merging two different metrics that happen to share query text.
    let mut canonical: Vec<&MonitoringMetricDescriptor> = Vec::new();
    let mut seen_identities = HashSet::new();
    for descriptor in descriptors {
        if seen_identities.insert(metric_descriptor_identity(descriptor)) {
            canonical.push(descriptor);
        }
    }

    let mut selected = Vec::new();
    for metric_query_id in selection.metric_query_ids {
        let descriptor = canonical
            .iter()
            .copied()
            .find(|descriptor| descriptor.metric_query_id == Some(*metric_query_id))
            .ok_or_else(|| AppError::Validation(rejected_query_message.to_string()))?;
        selected.push(descriptor.clone());
    }
    if selection.require_selected_query_text && !selection.metric_query_ids.is_empty() {
        if requested_queries.is_empty()
            || !requested_queries
                .iter()
                .all(|query| selected.iter().any(|descriptor| descriptor.query == *query))
        {
            return Err(AppError::Validation(
                "Metric query text does not match the selected metric query id".to_string(),
            ));
        }
    } else if !requested_queries.is_empty() {
        for query in &requested_queries {
            let mut matches = canonical
                .iter()
                .copied()
                .filter(|descriptor| descriptor.query == *query);
            let descriptor = matches
                .next()
                .ok_or_else(|| AppError::Validation(rejected_query_message.to_string()))?;
            if matches.next().is_some() {
                return Err(AppError::Validation(
                    METRIC_QUERY_AMBIGUOUS_MESSAGE.to_string(),
                ));
            }
            selected.push(descriptor.clone());
        }
    } else if selection.metric_query_ids.is_empty() {
        selected.extend(
            canonical
                .iter()
                .take(max_queries)
                .map(|descriptor| (*descriptor).clone()),
        );
    }
    let mut seen_selected = HashSet::new();
    selected.retain(|descriptor| seen_selected.insert(metric_descriptor_identity(descriptor)));

    if selected.len() > max_queries {
        return Err(AppError::Validation(format!(
            "Metric query request must include at most {max_queries} queries"
        )));
    }

    Ok(LatestMetricQueries {
        descriptors: selected,
        message: None,
    })
}

fn collect_metric_query_values(raw_queries: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut queries = Vec::new();

    for raw_query in raw_queries {
        let query = raw_query.trim();
        if query.is_empty() {
            continue;
        }
        if seen.insert(query.to_string()) {
            queries.push(query.to_string());
        }
    }

    queries
}

async fn ensure_monitoring_config_write(
    state: &AppState,
    request_context: &RequestContext,
    action: Action,
) -> Result<(), AppError> {
    build_policy_evaluation_service(state)
        .ensure_access(request_context, action, ResourceType::Monitoring, None)
        .await
}

/// Resolve an optional monitoring-write verdict without swallowing
/// infrastructure errors.
///
/// Quick-start always requires Create for its composite assignment/preset work;
/// its transaction additionally needs the Update verdict for an existing slug.
async fn monitoring_config_write_allowed(
    state: &AppState,
    request_context: &RequestContext,
    action: Action,
) -> Result<bool, AppError> {
    match ensure_monitoring_config_write(state, request_context, action).await {
        Ok(()) => Ok(true),
        Err(AppError::Forbidden(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Gate binding a named secret to a monitoring query source.
///
/// A query URL is caller controlled and the resolver sends the bound secret as
/// a bearer token to that URL. Binding is therefore disclosure-equivalent and
/// requires the canonical per-secret `Secret × SecretVariable` authority in
/// addition to the caller's applicable monitoring Create or Update authority.
/// Check authorization before loading the secret so an unauthorized caller
/// cannot distinguish an existing secret from an absent one.
async fn ensure_query_source_credential_use(
    state: &AppState,
    request_context: &RequestContext,
    credential_secret_id: Option<Uuid>,
) -> Result<(), AppError> {
    let Some(secret_id) = credential_secret_id else {
        return Ok(());
    };

    // Match the secret-value routes exactly: the canonical prefixed resource id
    // preserves per-secret allow/deny decisions and the PAT scope ceiling.
    let resource_id = format!("secret_variable:{secret_id}");
    build_policy_evaluation_service(state)
        .ensure_access(
            request_context,
            Action::Secret,
            ResourceType::SecretVariable,
            Some(&resource_id),
        )
        .await?;

    let secret = state
        .repositories
        .secrets
        .get_variable_by_id(secret_id)
        .await?
        .ok_or_else(|| {
            AppError::Validation(
                "credential_ref must identify an existing named secret".to_string(),
            )
        })?;
    if secret.kind != SECRET_KIND_NAMED {
        return Err(AppError::Validation(
            "credential_ref must identify an existing named secret".to_string(),
        ));
    }
    if secret.is_protected {
        return Err(AppError::Forbidden(
            "Protected named secrets cannot be used by monitoring query sources".to_string(),
        ));
    }

    Ok(())
}

/// Gate binding a named secret to a monitoring alert source.
///
/// An alert source URL is caller controlled and the poller sends the bound
/// secret as a bearer token to that URL. Binding is therefore
/// disclosure-equivalent and requires the canonical per-secret
/// `Secret × SecretVariable` authority in addition to the caller's applicable
/// monitoring Create or Update authority. Check authorization before loading
/// the secret so an unauthorized caller cannot distinguish an existing secret
/// from an absent one.
async fn ensure_alert_source_credential_use(
    state: &AppState,
    request_context: &RequestContext,
    credential_secret_id: Option<Uuid>,
) -> Result<(), AppError> {
    let Some(secret_id) = credential_secret_id else {
        return Ok(());
    };

    // Match the secret-value routes exactly: the canonical prefixed resource id
    // preserves per-secret allow/deny decisions and the PAT scope ceiling.
    let resource_id = format!("secret_variable:{secret_id}");
    build_policy_evaluation_service(state)
        .ensure_access(
            request_context,
            Action::Secret,
            ResourceType::SecretVariable,
            Some(&resource_id),
        )
        .await?;

    let secret = state
        .repositories
        .secrets
        .get_variable_by_id(secret_id)
        .await?
        .ok_or_else(|| {
            AppError::Validation(
                "credential_ref must identify an existing named secret".to_string(),
            )
        })?;
    if secret.kind != SECRET_KIND_NAMED {
        return Err(AppError::Validation(
            "credential_ref must identify an existing named secret".to_string(),
        ));
    }
    if secret.is_protected {
        return Err(AppError::Forbidden(
            "Protected named secrets cannot be used by monitoring alert sources".to_string(),
        ));
    }

    Ok(())
}

/// Toggle of which connection-target metadata label groups the service-discovery output emits.
///
/// Target basics (host_id/name/kind/address) are always emitted and are not part
/// of this set.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SdLabelGroupsDto {
    pub location: bool,
    pub tenant: bool,
    pub role: bool,
    pub status: bool,
    pub hardware: bool,
    pub network: bool,
    pub contacts: bool,
    pub description: bool,
    pub identifiers: bool,
    #[serde(default = "default_sd_statuses")]
    pub device_statuses: Vec<String>,
    #[serde(default = "default_sd_statuses")]
    pub site_statuses: Vec<String>,
    /// Allowlisted non-secret scalar custom field definition IDs emitted as `piping_cf_<name>`.
    #[serde(default)]
    pub custom_field_ids: Vec<Uuid>,
}

fn default_sd_statuses() -> Vec<String> {
    vec!["active".to_string()]
}

impl From<MonitoringSdLabelGroups> for SdLabelGroupsDto {
    fn from(groups: MonitoringSdLabelGroups) -> Self {
        Self {
            location: groups.location,
            tenant: groups.tenant,
            role: groups.role,
            status: groups.status,
            hardware: groups.hardware,
            network: groups.network,
            contacts: groups.contacts,
            description: groups.description,
            identifiers: groups.identifiers,
            device_statuses: groups.device_statuses,
            site_statuses: groups.site_statuses,
            custom_field_ids: groups.custom_field_ids,
        }
    }
}

impl From<SdLabelGroupsDto> for MonitoringSdLabelGroups {
    fn from(dto: SdLabelGroupsDto) -> Self {
        Self {
            location: dto.location,
            tenant: dto.tenant,
            role: dto.role,
            status: dto.status,
            hardware: dto.hardware,
            network: dto.network,
            contacts: dto.contacts,
            description: dto.description,
            identifiers: dto.identifiers,
            device_statuses: dto.device_statuses,
            site_statuses: dto.site_statuses,
            custom_field_ids: dto.custom_field_ids,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SdLabelSettingsResponse {
    pub groups: SdLabelGroupsDto,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct SdLabelSettingsPayload {
    pub groups: SdLabelGroupsDto,
}

// ===========================================================================
// Inspector-side CRUD: query sources, metric queries, metric sets, assignments
// ===========================================================================

const MONITORING_SCOPE_TYPES: [&str; 10] = [
    "global",
    "site",
    "tenant",
    "role",
    "connection_target",
    "device",
    "virtual_machine",
    "vm",
    "service",
    "ip_address",
];
const MONITORING_SOURCE_TYPES: [&str; 3] = ["prometheus", "victoriametrics", "zabbix"];

/// Validate a scope_type/scope_id pair against the canonical scope rule
/// (`global` ⟺ `scope_id is None`). Returns the normalized lowercase scope_type.
fn validate_monitoring_scope(scope_type: &str, scope_id: Option<Uuid>) -> Result<String, AppError> {
    let scope_type = scope_type.trim().to_ascii_lowercase();
    if !MONITORING_SCOPE_TYPES.contains(&scope_type.as_str()) {
        return Err(AppError::Validation(format!(
            "scope_type must be one of: {}",
            MONITORING_SCOPE_TYPES.join(", ")
        )));
    }
    if scope_type == "global" {
        if scope_id.is_some() {
            return Err(AppError::Validation(
                "scope_id must be omitted when scope_type is `global`".to_string(),
            ));
        }
    } else if scope_id.is_none() {
        return Err(AppError::Validation(format!(
            "scope_id is required when scope_type is `{scope_type}`"
        )));
    }
    Ok(scope_type)
}

/// The inventory content type a monitoring scope names, when the scope is an
/// addressable record rather than a coarse collection.
///
/// Only `ip_address` has an owner-gated target today: the older tokens
/// (`site`, `tenant`, `role`, `device`, ...) keep their historical shape-only
/// validation, so this mapping grows together with the scope owner instead of
/// reinterpreting existing assignments. `global` names no object.
fn monitoring_scope_object_type(scope_type: &str) -> Option<&'static str> {
    match scope_type {
        "ip_address" => Some("ipam.ipaddress"),
        _ => None,
    }
}

/// Authorize the stored target a normalized monitoring scope names.
///
/// `validate_monitoring_scope` stays sync and pure; this async companion adds
/// the canonical per-target `Inventory` authority for a scope that selects an
/// `ipam.ipaddress` record.
///
/// A monitoring assignment only REFERENCES the record — it never updates it — so
/// the bar is canonical `Read`, not `Update`: a legitimate monitoring writer who
/// may read the address but not edit it must still be able to bind it, while the
/// monitoring mutation itself stays gated by `ensure_monitoring_config_write`.
///
/// The primitive answers `NotFound` for an absent target and `Forbidden` for an
/// unreadable one; a scope reference must not tell those apart, so both collapse
/// into one generic `NotFound` body without the id or any label. Every other
/// variant (database, transport, internal) passes through unchanged.
async fn validate_monitoring_scope_target(
    state: &AppState,
    request_context: &RequestContext,
    scope_type: &str,
    scope_id: Option<Uuid>,
) -> Result<(), AppError> {
    let Some(object_type) = monitoring_scope_object_type(scope_type) else {
        return Ok(());
    };
    // A scope that names a record always carries its id (the shape check ran
    // first); only `global` omits it and has no target.
    let Some(id) = scope_id else {
        return Ok(());
    };
    ensure_association_target_access(state, request_context, Action::Read, object_type, id)
        .await
        .map_err(mask_monitoring_scope_target_error)
}

/// The one body a monitoring scope answers when its target is absent or
/// unreadable. It names nothing: no id, no label, no record field.
const MONITORING_SCOPE_TARGET_NOT_FOUND: &str = "Monitoring scope target not found";

/// Collapse the canonical association-target read answers into one outcome.
///
/// `ensure_association_target_access` distinguishes a missing target
/// (`NotFound`) from an unreadable one (`Forbidden`). Binding a scope must not
/// become an existence oracle, so both become the same `NotFound` variant with
/// the same generic message. Only those two variants are rewritten: database,
/// transport and internal failures keep their own variant and status.
fn mask_monitoring_scope_target_error(error: AppError) -> AppError {
    match error {
        AppError::NotFound(_) | AppError::Forbidden(_) => {
            AppError::NotFound(MONITORING_SCOPE_TARGET_NOT_FOUND.to_string())
        }
        other => other,
    }
}

/// Validate that the given value is one of `allowed`, returning the normalized
/// lowercase value.
fn validate_enum_value(field: &str, value: &str, allowed: &[&str]) -> Result<String, AppError> {
    let value = value.trim().to_ascii_lowercase();
    if !allowed.contains(&value.as_str()) {
        return Err(AppError::Validation(format!(
            "{field} must be one of: {}",
            allowed.join(", ")
        )));
    }
    Ok(value)
}

/// Coerce an optional JSON value into a JSON object, defaulting to `{}`.
fn validate_json_object(field: &str, value: Option<Value>) -> Result<Value, AppError> {
    match value {
        Some(Value::Object(map)) => Ok(Value::Object(map)),
        None | Some(Value::Null) => Ok(Value::Object(serde_json::Map::new())),
        Some(_) => Err(AppError::Validation(format!(
            "{field} must be a JSON object"
        ))),
    }
}

/// Deserialize the public named-secret reference grammar exactly once at the
/// REST boundary. `Uuid::parse_str` deliberately accepts additional legacy
/// spellings (compact, braced, and `urn:uuid:`), but query-source APIs accept
/// only canonical lower-case, hyphenated UUID text. The migration is the sole
/// compatibility path for those historical stored spellings.
fn deserialize_optional_canonical_uuid<'de, D>(deserializer: D) -> Result<Option<Uuid>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .map(|raw| {
            let parsed = Uuid::parse_str(&raw)
                .map_err(|_| serde::de::Error::custom("credential_ref must be a canonical UUID"))?;
            if raw != parsed.hyphenated().to_string() {
                return Err(serde::de::Error::custom(
                    "credential_ref must be a canonical UUID",
                ));
            }
            Ok(parsed)
        })
        .transpose()
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct MonitoringScopeListQuery {
    pub scope_type: Option<String>,
    pub scope_id: Option<String>,
    pub enabled: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub query_source_id: Option<String>,
    pub alert_source_id: Option<String>,
    pub metric_set_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use piping_monitoring::domain::{
        HostMonitoringConfig, LatestMetricSourceInfo, MonitoringScrapeConfig,
        ResolvedMetricQuerySource,
    };
    use piping_inventory_domain::inventory::domain::{
        DiscoveryInterfaceAddress, DiscoveryIpAddress, DiscoveryIpAddressParent,
        DiscoveryServiceIdentity, DiscoveryServiceParent,
    };

    use super::*;
    use piping_monitoring::application::coverage::{
        CoverageReason, DiscoveryTargetBlock,
    };
    use axum::http::StatusCode;
    use piping_inventory_domain::inventory::infrastructure::persistence::IpAddressRecord;

    #[test]
    fn metric_test_private_resolution_is_provenance_and_authority_gated() {
        // A URL matching an admin-created source is trusted on the
        // monitoring-config branch...
        assert!(metric_test_allows_private_resolution(true, None));
        // ...but the target-scoped branch keeps the strict guard even for a
        // matched source, so it cannot reach an internal backend with the
        // source's admin credential.
        assert!(!metric_test_allows_private_resolution(
            true,
            Some(Uuid::nil())
        ));
        // An ad-hoc URL never earns the bypass.
        assert!(!metric_test_allows_private_resolution(false, None));
        assert!(!metric_test_allows_private_resolution(
            false,
            Some(Uuid::nil())
        ));
    }

    fn discovery_options() -> DiscoveryRequestOptions {
        DiscoveryRequestOptions {
            kind_label: None,
            target_source: TargetSource::Address,
            grouping: GroupingMode::PerTarget,
            group_fields: Vec::new(),
            default_port: Some(9100),
            default_scheme: "http".to_string(),
            default_metrics_path: "/metrics".to_string(),
            default_job: Some("node".to_string()),
            device_job: None,
            vm_job: None,
            dedup_targets: true,
            page: DiscoveryPage {
                limit: 100,
                offset: 0,
            },
            filters: DiscoveryHostFilters {
                host_id: None,
                host_ids: None,
                kinds: None,
                site_id: None,
                tenant_id: None,
                role_id: None,
                status: None,
                site_status: None,
                allowed_statuses: None,
                allowed_site_statuses: None,
                search: None,
                fetch_limit: 100,
                fetch_offset: 0,
            },
            extra_labels: HashMap::new(),
            with_port: true,
        }
    }

    fn discovery_host() -> DiscoveryHost {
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
            platform_id: None,
            platform_name: None,
            tags: Vec::new(),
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
            monitoring: HostMonitoringConfig {
                scrapes: vec![
                    MonitoringScrapeConfig {
                        name: Some("node".to_string()),
                        job: Some("node-exporter".to_string()),
                        ..MonitoringScrapeConfig::default()
                    },
                    MonitoringScrapeConfig {
                        name: Some("postgres".to_string()),
                        target: Some("db.internal".to_string()),
                        job: Some("postgres-exporter".to_string()),
                        metrics_path: Some("/pgmetrics".to_string()),
                        port: Some(9187),
                        ..MonitoringScrapeConfig::default()
                    },
                ],
                ..HostMonitoringConfig::default()
            },
        }
    }

    fn metric_descriptors() -> Vec<MonitoringMetricDescriptor> {
        vec![
            MonitoringMetricDescriptor {
                name: "load1".to_string(),
                label: Some("Load 1m".to_string()),
                query: "node_load1{piping_host_name=\"db-01\"}".to_string(),
                unit: Some("load".to_string()),
                value_type: Some("number".to_string()),
                widget_type: Some("stat".to_string()),
                description: None,
                source_type: Some("prometheus".to_string()),
                query_type: Some("promql".to_string()),
                options: Value::Object(Default::default()),
                show_in_list: false,
                list_render: "auto".to_string(),
                metric_query_id: None,
                category: None,
                semantic: None,
            },
            MonitoringMetricDescriptor {
                name: "pg_up".to_string(),
                label: None,
                query: "pg_up{piping_host_name=\"db-01\"}".to_string(),
                unit: None,
                value_type: Some("state".to_string()),
                widget_type: Some("badge".to_string()),
                description: None,
                source_type: Some("prometheus".to_string()),
                query_type: Some("promql".to_string()),
                options: Value::Object(Default::default()),
                show_in_list: false,
                list_render: "auto".to_string(),
                metric_query_id: None,
                category: None,
                semantic: None,
            },
        ]
    }

    #[test]
    fn a_reached_provider_that_errors_still_reports_the_step_clamp() {
        // The step-clamp warning tells the user their chart is coarser than
        // they asked for. It was carried on the Zabbix error path and dropped
        // on the Prometheus one, so the same failure explained itself on one
        // backend and stayed silent on the other. Both now answer from
        // `provider_error_history`, so the warning survives either way.
        let clamp = Some("Step was auto-raised from 60s to 300s".to_string());
        let source = LatestMetricSourceInfo {
            name: Some("prom-1".to_string()),
            source_type: Some("prometheus".to_string()),
            configured_from: "site".to_string(),
            query_url: "http://prom.internal/api/v1/query".to_string(),
            credential_ref: None,
        };

        let response = provider_error_history(ProviderErrorHistory {
            query: "up",
            executed_query: "up{host=\"a\"}".to_string(),
            unit: Some("percent".to_string()),
            value_type: Some("number".to_string()),
            source,
            clamp_message: clamp.clone(),
            error: "upstream refused the connection".to_string(),
        });

        assert_eq!(
            response.message, clamp,
            "a provider error must not swallow the step-clamp warning"
        );
        assert_eq!(
            response.error.as_deref(),
            Some("upstream refused the connection")
        );
        assert!(response.configured, "the source was configured and reached");
        assert!(response.series.is_empty(), "an error carries no series");
    }

    #[test]
    fn connection_target_resource_id_is_canonical_for_scope_matching() {
        let host_id = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();

        assert_eq!(
            connection_target_resource_id(host_id),
            "connection_target:11111111-1111-1111-1111-111111111111"
        );
    }

    #[test]
    fn service_discovery_query_parser_accepts_repeated_vector_keys() {
        let query = parse_service_discovery_query(Some(
            "label=env%3Dprod&label=team%3Aplatform&search=db&limit=50".to_string(),
        ))
        .expect("query");

        assert_eq!(query.search, Some("db".to_string()));
        assert_eq!(query.limit, Some(50));
        assert_eq!(
            query.label,
            vec!["env=prod".to_string(), "team:platform".to_string()]
        );
    }

    #[test]
    fn service_discovery_query_parser_treats_empty_input_as_absent_options() {
        let query = parse_service_discovery_query(None).expect("empty query");

        assert!(query.token.is_none());
        assert!(query.port.is_none());
        assert!(query.site_id.is_none());
        assert!(query.label.is_empty());
    }

    #[test]
    fn service_discovery_query_parser_uses_the_last_non_empty_scalar() {
        let query = parse_service_discovery_query(Some(
            "search=first&search=%20%20&search=last".to_string(),
        ))
        .expect("repeated scalar query");

        assert_eq!(query.search.as_deref(), Some("last"));
    }

    #[test]
    fn service_discovery_query_parser_rejects_a_port_above_u16() {
        let error = parse_service_discovery_query(Some("port=65536".to_string()))
            .expect_err("overflowing port must be rejected");

        assert!(matches!(
            error,
            AppError::Validation(message)
                if message == "Query parameter `port` has an invalid value"
        ));
    }

    #[test]
    fn latest_metrics_query_parser_accepts_repeated_query_keys() {
        let host_id = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        let query = parse_latest_metrics_query(Some(format!(
            "target_id={host_id}&query=up&query=node_load1"
        )))
        .expect("query");

        assert_eq!(query.target_id, Some(host_id));
        assert_eq!(
            query.query,
            vec!["up".to_string(), "node_load1".to_string()]
        );
    }

    #[test]
    fn latest_metrics_query_parser_rejects_a_malformed_target_id() {
        let error = parse_latest_metrics_query(Some("target_id=not-a-uuid&query=up".to_string()))
            .expect_err("malformed target id must be rejected");

        assert!(matches!(
            error,
            AppError::Validation(message)
                if message == "Query parameter `target_id` has an invalid value"
        ));
    }

    #[test]
    fn host_labels_query_ignores_empty_values_and_trims_ids() {
        let host_id = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        let ids = parse_host_labels_query(Some(format!(
            "host_id=&host_id=%20{host_id}%20&host_id=%20"
        )))
        .expect("host labels query");

        assert_eq!(ids, vec![host_id]);
    }

    #[test]
    fn host_labels_query_rejects_a_malformed_non_empty_id() {
        let error = parse_host_labels_query(Some("host_id=%20bad-id%20".to_string()))
            .expect_err("malformed host id must be rejected");

        assert!(matches!(
            error,
            AppError::Validation(message)
                if message == "Query parameter `host_id` has an invalid value"
        ));
    }

    #[test]
    fn exporter_catalog_request_normalizes_defaults_and_labels() {
        let input = validate_exporter_catalog(ExporterCatalogRequest {
            name: "  NGINX Vhost Exporter  ".to_string(),
            slug: " NGINX_Vhost.Exporter ".to_string(),
            exporter_type: None,
            description: Some("  vhost scrape profile  ".to_string()),
            default_job: None,
            default_scheme: Some("HTTP".to_string()),
            default_port: Some(9113),
            default_metrics_path: Some("metrics".to_string()),
            default_target_source: None,
            labels: Some(serde_json::json!({ "component": "nginx" })),
            enabled: None,
        })
        .expect("valid exporter catalog request");

        assert_eq!(input.slug, "nginx-vhost-exporter");
        assert_eq!(input.name, "nginx vhost exporter");
        assert_eq!(input.exporter_type, "nginx-vhost-exporter");
        assert_eq!(input.description.as_deref(), Some("vhost scrape profile"));
        assert_eq!(input.default_job, "nginx-vhost-exporter");
        assert_eq!(input.default_scheme, "http");
        assert_eq!(input.default_port, Some(9113));
        assert_eq!(input.default_metrics_path, "/metrics");
        assert_eq!(input.default_target_source, "host_address");
        assert_eq!(input.labels, serde_json::json!({ "component": "nginx" }));
        assert!(input.enabled);
    }

    #[test]
    fn metric_query_collection_preserves_promql_commas() {
        let queries = collect_metric_query_values(&[
            "sum by(instance) (rate(http_requests_total{status=~\"5..\",job=\"api\"}[5m]))"
                .to_string(),
            "up".to_string(),
            "up".to_string(),
        ]);

        assert_eq!(
            queries,
            vec![
                "sum by(instance) (rate(http_requests_total{status=~\"5..\",job=\"api\"}[5m]))"
                    .to_string(),
                "up".to_string()
            ]
        );
    }

    #[test]
    fn build_discovered_targets_expands_multiple_scrapes() {
        let targets = build_discovered_targets(vec![discovery_host()], &discovery_options());

        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].target, "10.0.0.10:9100");
        assert_eq!(
            targets[0].labels.get("job").map(String::as_str),
            Some("node-exporter")
        );
        assert_eq!(
            targets[0].labels.get("piping_scrape").map(String::as_str),
            Some("node")
        );
        assert_eq!(targets[1].target, "db.internal:9187");
        assert_eq!(
            targets[1]
                .labels
                .get("__metrics_path__")
                .map(String::as_str),
            Some("/pgmetrics")
        );
        assert_eq!(
            targets[1].labels.get("job").map(String::as_str),
            Some("postgres-exporter")
        );
    }

    #[test]
    fn build_discovered_targets_preserves_label_override_precedence() {
        let mut options = discovery_options();
        options
            .extra_labels
            .insert("__scheme__".to_string(), "https".to_string());
        options
            .extra_labels
            .insert("job".to_string(), "request-job".to_string());
        let mut host = discovery_host();
        host.monitoring.scrapes[0]
            .labels
            .insert("job".to_string(), "scrape-job".to_string());

        let targets = build_discovered_targets(vec![host], &options);

        assert_eq!(targets[0].labels["__scheme__"], "https");
        assert_eq!(targets[0].labels["job"], "scrape-job");
    }

    #[test]
    fn build_discovered_targets_always_emits_stable_target_id_label() {
        let targets = build_discovered_targets(vec![discovery_host()], &discovery_options());
        let groups = build_target_groups(
            targets,
            GroupingMode::PerTarget,
            &[],
            true,
            &MonitoringSdLabelGroups::default(),
        );

        assert_eq!(groups.len(), 2);
        assert!(groups.iter().all(|group| {
            group
                .labels
                .get("piping_target_id")
                .is_some_and(|value| value == "00000000-0000-0000-0000-000000000000")
        }));
        assert!(
            groups
                .iter()
                .all(|group| !group.labels.contains_key("piping_host_id"))
        );
    }

    #[test]
    fn build_discovered_targets_without_exporter_assignments_is_empty() {
        let mut host = discovery_host();
        host.monitoring.scrapes.clear();

        let targets = build_discovered_targets(vec![host], &discovery_options());

        assert!(targets.is_empty());
    }

    #[test]
    fn build_discovered_targets_fans_out_interface_addresses() {
        let mut host = discovery_host();
        host.interface_addresses = vec![
            DiscoveryInterfaceAddress {
                name: "internal".to_string(),
                address: "10.0.0.1".to_string(),
                channel_address: None,
            },
            DiscoveryInterfaceAddress {
                name: "main".to_string(),
                address: "198.51.100.10".to_string(),
                channel_address: None,
            },
        ];
        host.monitoring.scrapes = vec![MonitoringScrapeConfig {
            name: Some("probe".to_string()),
            job: Some("probe".to_string()),
            target_source: Some("interface_addresses".to_string()),
            ..MonitoringScrapeConfig::default()
        }];

        let targets = build_discovered_targets(vec![host], &discovery_options());

        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].target, "10.0.0.1:9100");
        assert_eq!(targets[1].target, "198.51.100.10:9100");
        assert_eq!(
            targets[0]
                .labels
                .get("piping_target_address")
                .map(String::as_str),
            Some("10.0.0.1")
        );
        assert_eq!(
            targets[0]
                .labels
                .get("piping_interface")
                .map(String::as_str),
            Some("internal")
        );
        assert_eq!(
            targets[1]
                .labels
                .get("piping_interface")
                .map(String::as_str),
            Some("main")
        );
    }

    #[test]
    fn target_source_for_scrape_understands_tunnel_addresses() {
        let scrape = MonitoringScrapeConfig {
            target_source: Some("tunnel_addresses".to_string()),
            ..MonitoringScrapeConfig::default()
        };
        assert_eq!(
            target_source_for_scrape(&scrape, TargetSource::Address),
            TargetSource::TunnelAddresses
        );

        let scrape = MonitoringScrapeConfig {
            target_source: Some("tunnels".to_string()),
            ..MonitoringScrapeConfig::default()
        };
        assert_eq!(
            target_source_for_scrape(&scrape, TargetSource::Address),
            TargetSource::TunnelAddresses
        );
    }

    #[test]
    fn build_discovered_targets_fans_out_tunnel_addresses() {
        let mut host = discovery_host();
        host.contacts = Some("Operations (device) +15550101010 <ops@example.test>".to_string());
        host.tunnel_addresses = vec![
            DiscoveryInterfaceAddress {
                name: "primary".to_string(),
                address: "198.51.100.1".to_string(),
                channel_address: Some("192.0.2.10".to_string()),
            },
            DiscoveryInterfaceAddress {
                name: "backup".to_string(),
                address: "203.0.113.1".to_string(),
                channel_address: Some("192.0.2.20".to_string()),
            },
        ];
        host.monitoring.scrapes = vec![MonitoringScrapeConfig {
            name: Some("probe".to_string()),
            job: Some("probe".to_string()),
            target_source: Some("tunnel_addresses".to_string()),
            ..MonitoringScrapeConfig::default()
        }];

        let targets = build_discovered_targets(vec![host], &discovery_options());

        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].target, "198.51.100.1:9100");
        assert_eq!(targets[1].target, "203.0.113.1:9100");
        assert_eq!(
            targets[0]
                .labels
                .get("piping_target_address")
                .map(String::as_str),
            Some("198.51.100.1")
        );
        assert_eq!(
            targets[0]
                .labels
                .get("piping_interface")
                .map(String::as_str),
            Some("primary")
        );
        assert_eq!(
            targets[0]
                .labels
                .get("piping_channel_address")
                .map(String::as_str),
            Some("192.0.2.10")
        );
        assert_eq!(
            targets[1]
                .labels
                .get("piping_target_address")
                .map(String::as_str),
            Some("203.0.113.1")
        );
        assert_eq!(
            targets[1]
                .labels
                .get("piping_interface")
                .map(String::as_str),
            Some("backup")
        );
        assert_eq!(
            targets[1]
                .labels
                .get("piping_channel_address")
                .map(String::as_str),
            Some("192.0.2.20")
        );

        let groups = build_target_groups(
            targets,
            GroupingMode::PerTarget,
            &[],
            true,
            &MonitoringSdLabelGroups::default(),
        );
        assert!(groups.iter().all(|group| {
            group.labels.get("piping_contacts").map(String::as_str)
                == Some("Operations (device) +15550101010 <ops@example.test>")
        }));
    }

    #[test]
    fn build_discovered_targets_with_interface_source_and_no_interfaces_is_empty() {
        let mut options = discovery_options();
        options.target_source = TargetSource::InterfaceAddresses;
        let mut host = discovery_host();
        host.monitoring.scrapes = vec![MonitoringScrapeConfig {
            name: Some("probe".to_string()),
            job: Some("probe".to_string()),
            ..MonitoringScrapeConfig::default()
        }];

        let targets = build_discovered_targets(vec![host], &options);

        assert!(targets.is_empty());
    }

    /// A `service` discovery row: the service's own id, its parent id, the
    /// resolved address and the metrics port its assignment declares.
    fn service_host(
        service_id: Uuid,
        parent_id: Uuid,
        address: &str,
        port: Option<u16>,
    ) -> DiscoveryHost {
        let mut host = discovery_host();
        host.host_id = service_id;
        host.host_name = "postgres".to_string();
        host.host_address = address.to_string();
        host.kind = "service".to_string();
        host.service = Some(DiscoveryServiceIdentity {
            parent: DiscoveryServiceParent {
                id: parent_id,
                name: "db-01".to_string(),
                kind: "virtual_machine".to_string(),
            },
            address_source: (!address.is_empty()).then(|| "service_ipaddress".to_string()),
        });
        host.monitoring.scrapes = vec![MonitoringScrapeConfig {
            name: Some("postgres".to_string()),
            job: Some("postgres-exporter".to_string()),
            port,
            ..MonitoringScrapeConfig::default()
        }];
        host
    }

    #[test]
    fn service_targets_ignore_listener_global_and_query_ports() {
        let mut options = discovery_options();
        // The request `port` and the configured `sd_default_port` both land here.
        options.default_port = Some(9100);
        assert!(options.with_port);

        // No declared metrics port: the service has no target, because neither
        // the host default nor a listener port may stand in for it.
        let service = service_host(Uuid::from_u128(1), Uuid::from_u128(2), "198.51.100.7", None);
        assert!(build_discovered_targets(vec![service.clone()], &options).is_empty());

        // The same row as a host keeps the existing fallback, so the service
        // rule above is the only behavior that changed.
        let mut host = service;
        host.kind = "device".to_string();
        host.service = None;
        let targets = build_discovered_targets(vec![host], &options);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "198.51.100.7:9100");
        assert!(
            !targets[0].labels.contains_key("piping_service_port_source"),
            "the host default port is not an assignment-declared service endpoint"
        );
    }

    #[test]
    fn service_targets_keep_the_declared_metrics_port() {
        // The declared port is `item_port` else the exporter's default.
        let service = service_host(
            Uuid::from_u128(3),
            Uuid::from_u128(4),
            "198.51.100.7",
            Some(9187),
        );

        let mut options = discovery_options();
        options.default_port = Some(9100);
        options.with_port = false;
        let targets = build_discovered_targets(vec![service.clone()], &options);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "198.51.100.7:9187");
        // Provenance is stated as the resolved assignment chain; the listener
        // port and the host default are never its source.
        assert_eq!(
            targets[0]
                .labels
                .get("piping_service_port_source")
                .map(String::as_str),
            Some("assignment")
        );

        // A differing host default never adds a second endpoint.
        let mut options = discovery_options();
        options.default_port = Some(9100);
        let targets = build_discovered_targets(vec![service], &options);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "198.51.100.7:9187");
    }

    #[test]
    fn addressless_service_renders_no_target_for_any_source() {
        let service = service_host(Uuid::from_u128(5), Uuid::from_u128(6), "", Some(9187));
        assert!(build_discovered_targets(vec![service.clone()], &discovery_options()).is_empty());

        // A name source is no substitute for the missing address either.
        let mut options = discovery_options();
        options.target_source = TargetSource::Name;
        assert!(build_discovered_targets(vec![service], &options).is_empty());
    }

    /// The renderer and the coverage vocabulary read one decision: which
    /// precondition refused the candidate, address/name before port.
    #[test]
    fn service_target_block_names_the_missing_precondition() {
        let addressless = service_host(Uuid::from_u128(21), Uuid::from_u128(22), "", Some(9187));
        let no_port = service_host(
            Uuid::from_u128(23),
            Uuid::from_u128(24),
            "198.51.100.8",
            None,
        );
        let ready = service_host(
            Uuid::from_u128(25),
            Uuid::from_u128(26),
            "198.51.100.8",
            Some(9187),
        );
        let scrape_of = |host: &DiscoveryHost| host.monitoring.scrapes[0].clone();

        assert_eq!(
            service_target_block(&addressless, &scrape_of(&addressless)),
            Some(DiscoveryTargetBlock::NoAddress)
        );
        assert_eq!(
            service_target_block(&no_port, &scrape_of(&no_port)),
            Some(DiscoveryTargetBlock::NoMetricsPort)
        );
        assert_eq!(service_target_block(&ready, &scrape_of(&ready)), None);

        // A missing address blocks every scrape of the row, so it outranks a
        // ported scrape of the same row; a row whose scrapes are otherwise
        // renderable is not blocked at all.
        let ported = MonitoringScrapeConfig {
            port: Some(9110),
            ..scrape_of(&addressless)
        };
        assert_eq!(
            scrape_target_block_for_scrapes(
                &addressless,
                &[scrape_of(&addressless), ported.clone()],
                TargetSource::Address
            ),
            Some(DiscoveryTargetBlock::NoAddress)
        );
        assert_eq!(
            scrape_target_block_for_scrapes(
                &ready,
                &[scrape_of(&ready), ported],
                TargetSource::Address
            ),
            None
        );

        // A host row has no render precondition.
        let mut host = discovery_host();
        host.monitoring.scrapes = vec![MonitoringScrapeConfig::default()];
        assert_eq!(
            service_target_block(&host, &host.monitoring.scrapes[0]),
            None
        );
        assert_eq!(
            scrape_target_block_for_scrapes(
                &host,
                &host.monitoring.scrapes.clone(),
                TargetSource::Address
            ),
            None
        );
    }

    /// An address row names its own closed reason through the same decision:
    /// a missing declared port is `no_metrics_port`, a missing own DNS name under
    /// a name source is `no_target`, and the target precondition outranks the
    /// port across the row's scrapes. No foreign endpoint is ever emitted.
    #[test]
    fn address_target_block_names_the_missing_precondition() {
        let ip_id = Uuid::from_u128(231);
        let no_port = ip_address_host(ip_id, "192.0.2.10", None);
        assert_eq!(
            scrape_target_block_for_scrapes(
                &no_port,
                &no_port.monitoring.scrapes.clone(),
                TargetSource::Address
            )
            .map(DiscoveryTargetBlock::reason),
            Some(CoverageReason::NoMetricsPort)
        );

        let ported = ip_address_host(ip_id, "192.0.2.10", Some(9111));
        let named = MonitoringScrapeConfig {
            target_source: Some("name".to_string()),
            ..ported.monitoring.scrapes[0].clone()
        };
        // The row declares no `dns_name`, so a name source has no target: the
        // address and the assigned parent's hostname are never substituted.
        assert_eq!(
            scrape_target_block_for_scrapes(&ported, &[named.clone()], TargetSource::Address)
                .map(DiscoveryTargetBlock::reason),
            Some(CoverageReason::NoTarget)
        );
        assert!(
            build_discovered_targets_for_scrape_bounded(&ported, &named, &discovery_options(), 10)
                .is_empty()
        );

        // A row whose scrapes are all blocked names the target precondition over
        // the missing port: the renderer never reaches the port without a
        // target. One renderable scrape would mean the row is not blocked at
        // all, which is why coverage consults this only for an empty target set.
        let portless = MonitoringScrapeConfig {
            port: None,
            ..ported.monitoring.scrapes[0].clone()
        };
        assert_eq!(
            scrape_target_block_for_scrapes(&ported, &[portless, named], TargetSource::Address)
                .map(DiscoveryTargetBlock::reason),
            Some(CoverageReason::NoTarget)
        );

        // The row's own endpoint is renderable, so it is not blocked at all.
        assert_eq!(
            scrape_target_block_for_scrapes(
                &ported,
                &ported.monitoring.scrapes.clone(),
                TargetSource::Address
            ),
            None
        );

        // An explicit assignment target naming another endpoint is refused and
        // nothing is emitted, so no foreign override can reach the feed.
        let foreign = MonitoringScrapeConfig {
            target: Some("10.9.9.9:9111".to_string()),
            ..ported.monitoring.scrapes[0].clone()
        };
        assert_eq!(
            scrape_target_block(&ported, &foreign, TargetSource::Address),
            Some(DiscoveryTargetBlock::TargetOverrideConflict)
        );
        assert!(
            build_discovered_targets_for_scrape_bounded(
                &ported,
                &foreign,
                &discovery_options(),
                10
            )
            .is_empty()
        );
    }

    #[test]
    fn services_on_one_parent_stay_distinct_targets() {
        let parent_id = Uuid::from_u128(30);
        let postgres = service_host(Uuid::from_u128(31), parent_id, "198.51.100.7", Some(9187));
        let mut app = service_host(Uuid::from_u128(32), parent_id, "198.51.100.7", Some(9110));
        app.host_name = "app".to_string();

        let targets =
            build_discovered_targets(vec![postgres.clone(), app.clone()], &discovery_options());
        assert_eq!(targets.len(), 2);

        let groups = build_target_groups(
            targets,
            GroupingMode::PerTarget,
            &[],
            true,
            &MonitoringSdLabelGroups::default(),
        );
        assert_eq!(
            groups.len(),
            2,
            "one group per service, never merged by parent"
        );
        let mut targets = groups
            .iter()
            .map(|group| group.targets.clone())
            .collect::<Vec<_>>();
        targets.sort();
        assert_eq!(
            targets,
            vec![
                vec!["198.51.100.7:9110".to_string()],
                vec!["198.51.100.7:9187".to_string()],
            ]
        );

        // Distinct service identities, one shared parent identity.
        let mut service_ids = groups
            .iter()
            .map(|group| group.labels["piping_service_id"].clone())
            .collect::<Vec<_>>();
        service_ids.sort();
        service_ids.dedup();
        assert_eq!(service_ids.len(), 2);
        for group in &groups {
            assert_eq!(
                group.labels["piping_service_parent_id"],
                parent_id.to_string()
            );
            assert_eq!(
                group.labels["piping_target_id"],
                group.labels["piping_service_id"]
            );
            assert_ne!(
                group.labels["piping_service_id"],
                group.labels["piping_service_parent_id"]
            );
        }

        // Host identifiers stay host-owned even when the operator enables them:
        // a service id never lands on `piping_host_id`.
        let identifiers = MonitoringSdLabelGroups {
            identifiers: true,
            ..MonitoringSdLabelGroups::default()
        };
        let groups = build_target_groups(
            build_discovered_targets(vec![postgres, app], &discovery_options()),
            GroupingMode::PerTarget,
            &[],
            true,
            &identifiers,
        );
        assert_eq!(groups.len(), 2);
        assert!(
            groups
                .iter()
                .all(|group| !group.labels.contains_key("piping_host_id"))
        );
        assert!(groups.iter().all(|group| {
            group.labels.get("piping_service_id").is_some()
                && group.labels.get("piping_service_parent_id").is_some()
        }));
    }

    #[test]
    fn fhrp_parent_service_renders_its_bound_service_address() {
        let mut service = service_host(
            Uuid::from_u128(40),
            Uuid::from_u128(41),
            "203.0.113.9",
            Some(9110),
        );
        let identity = service.service.as_mut().expect("service identity");
        identity.parent = DiscoveryServiceParent {
            id: Uuid::from_u128(41),
            name: "ipv4 12".to_string(),
            kind: "fhrpgroup".to_string(),
        };
        identity.address_source = Some("service_ipaddress".to_string());

        let targets = build_discovered_targets(vec![service.clone()], &discovery_options());
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "203.0.113.9:9110");

        let groups = build_target_groups(
            targets,
            GroupingMode::PerTarget,
            &[],
            true,
            &MonitoringSdLabelGroups::default(),
        );
        assert_eq!(groups[0].labels["piping_service_parent_kind"], "fhrpgroup");
        assert_eq!(
            groups[0].labels["piping_service_address_source"],
            "service_ipaddress"
        );

        // An FHRP group owns addresses but is not a named host: a name source
        // refuses instead of rendering its generated label as a DNS name.
        let mut options = discovery_options();
        options.target_source = TargetSource::Name;
        assert!(build_discovered_targets(vec![service], &options).is_empty());
    }

    #[test]
    fn device_and_virtual_machine_targets_are_unchanged() {
        fn labels(entries: &[(&str, &str)]) -> HashMap<String, String> {
            entries
                .iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                .collect()
        }

        let mut device = discovery_host();
        device.host_id = Uuid::from_u128(100);
        device.host_name = "sw-01".to_string();
        device.host_address = "10.0.0.11".to_string();
        device.kind = "device".to_string();
        let vm = discovery_host();

        let targets = build_discovered_targets(vec![device, vm], &discovery_options());
        let groups = build_target_groups(
            targets,
            GroupingMode::PerTarget,
            &[],
            true,
            &MonitoringSdLabelGroups::default(),
        );
        assert_eq!(groups.len(), 4);

        // Keyed by rendered target and target id: the rendered page order is a
        // grouping detail, the target/label pair is the contract.
        let rendered = groups
            .into_iter()
            .map(|group| {
                let key = (
                    group.targets.join(","),
                    group.labels["piping_target_id"].clone(),
                );
                (key, group.labels)
            })
            .collect::<HashMap<_, _>>();
        let nil_id = "00000000-0000-0000-0000-000000000000";
        let device_id = "00000000-0000-0000-0000-000000000064";

        assert_eq!(
            rendered[&("10.0.0.10:9100".to_string(), nil_id.to_string())],
            labels(&[
                ("__metrics_path__", "/metrics"),
                ("__scheme__", "http"),
                ("job", "node-exporter"),
                ("piping_host_address", "10.0.0.10"),
                ("piping_host_name", "db-01"),
                ("piping_job", "node-exporter"),
                ("piping_scrape", "node"),
                ("piping_status", "active"),
                ("piping_target_address", "10.0.0.10"),
                ("piping_target_id", nil_id),
                ("piping_target_kind", "virtual_machine"),
            ])
        );
        assert_eq!(
            rendered[&("db.internal:9187".to_string(), nil_id.to_string())],
            labels(&[
                ("__metrics_path__", "/pgmetrics"),
                ("__scheme__", "http"),
                ("job", "postgres-exporter"),
                ("piping_host_address", "10.0.0.10"),
                ("piping_host_name", "db-01"),
                ("piping_job", "postgres-exporter"),
                ("piping_scrape", "postgres"),
                ("piping_status", "active"),
                ("piping_target_address", "db.internal"),
                ("piping_target_id", nil_id),
                ("piping_target_kind", "virtual_machine"),
            ])
        );
        assert_eq!(
            rendered[&("10.0.0.11:9100".to_string(), device_id.to_string())],
            labels(&[
                ("__metrics_path__", "/metrics"),
                ("__scheme__", "http"),
                ("job", "node-exporter"),
                ("piping_host_address", "10.0.0.11"),
                ("piping_host_name", "sw-01"),
                ("piping_job", "node-exporter"),
                ("piping_scrape", "node"),
                ("piping_status", "active"),
                ("piping_target_address", "10.0.0.11"),
                ("piping_target_id", device_id),
                ("piping_target_kind", "device"),
            ])
        );
        assert_eq!(
            rendered[&("db.internal:9187".to_string(), device_id.to_string())],
            labels(&[
                ("__metrics_path__", "/pgmetrics"),
                ("__scheme__", "http"),
                ("job", "postgres-exporter"),
                ("piping_host_address", "10.0.0.11"),
                ("piping_host_name", "sw-01"),
                ("piping_job", "postgres-exporter"),
                ("piping_scrape", "postgres"),
                ("piping_status", "active"),
                ("piping_target_address", "db.internal"),
                ("piping_target_id", device_id),
                ("piping_target_kind", "device"),
            ])
        );

        // No service-only identity label leaks onto a host target.
        assert!(
            rendered
                .values()
                .all(|labels| { !labels.keys().any(|key| key.starts_with("piping_service_")) })
        );
    }

    #[test]
    fn single_group_omits_target_specific_interface_labels() {
        let mut host = discovery_host();
        host.interface_addresses = vec![
            DiscoveryInterfaceAddress {
                name: "internal".to_string(),
                address: "10.0.0.1".to_string(),
                channel_address: None,
            },
            DiscoveryInterfaceAddress {
                name: "main".to_string(),
                address: "198.51.100.10".to_string(),
                channel_address: None,
            },
        ];
        host.monitoring.scrapes = vec![MonitoringScrapeConfig {
            name: Some("probe".to_string()),
            job: Some("probe".to_string()),
            target_source: Some("interface_addresses".to_string()),
            ..MonitoringScrapeConfig::default()
        }];

        let targets = build_discovered_targets(vec![host], &discovery_options());
        let groups = build_target_groups(
            targets,
            GroupingMode::SingleGroup,
            &[],
            true,
            &MonitoringSdLabelGroups::default(),
        );

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].targets.len(), 2);
        assert!(!groups[0].labels.contains_key("piping_target_address"));
        assert!(!groups[0].labels.contains_key("piping_interface"));
    }

    #[test]
    fn service_discovery_hosts_can_include_metrics_only_configs() {
        let db_host = discovery_host();

        let mut web_host = discovery_host();
        web_host.host_id = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        web_host.host_name = "web-01".to_string();
        web_host.host_address = "10.0.0.20".to_string();
        web_host.monitoring.scrapes.clear();
        web_host.monitoring.metrics = metric_descriptors();

        let hosts = vec![db_host, web_host];
        let targets = build_discovered_targets(hosts.clone(), &discovery_options());

        assert_eq!(targets.len(), 2);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].host_name, "db-01");
        assert_eq!(hosts[1].host_name, "web-01");
    }

    fn target_scoped_selection(
        queries: &[String],
        metric_query_ids: &[Uuid],
        descriptors: &[MonitoringMetricDescriptor],
        max_queries: usize,
    ) -> Result<LatestMetricQueries, AppError> {
        select_latest_metric_descriptors(
            MetricDescriptorSelection {
                queries,
                metric_query_ids,
                require_selected_query_text: false,
            },
            descriptors,
            max_queries,
            "Connection target has no configured metric descriptors",
            "Connection-target metric queries must match configured connection target metric descriptors",
        )
    }

    #[test]
    fn target_scoped_latest_defaults_to_configured_descriptors() {
        let selected =
            target_scoped_selection(&[], &[], &metric_descriptors(), 1).expect("queries");

        assert_eq!(
            selected.descriptors[0].query,
            "node_load1{piping_host_name=\"db-01\"}"
        );
        assert!(selected.message.is_none());
    }

    #[test]
    fn explicit_latest_query_list_rejects_limit_overflow_instead_of_truncating() {
        let descriptors = metric_descriptors();
        let queries = descriptors
            .iter()
            .map(|descriptor| descriptor.query.clone())
            .collect::<Vec<_>>();

        let error = target_scoped_selection(&queries, &[], &descriptors, 1)
            .expect_err("explicit overflow should fail");

        assert!(matches!(error, AppError::Validation(_)));
    }

    #[test]
    fn target_scoped_latest_rejects_unconfigured_query() {
        let error = target_scoped_selection(&["up".to_string()], &[], &metric_descriptors(), 10)
            .expect_err("unconfigured query must fail");

        assert!(matches!(error, AppError::Validation(_)));
    }

    #[test]
    fn global_latest_rejects_unconfigured_query() {
        let error = select_latest_metric_descriptors(
            MetricDescriptorSelection {
                queries: &["up".to_string()],
                metric_query_ids: &[],
                require_selected_query_text: false,
            },
            &metric_descriptors(),
            10,
            "No configured metric descriptors are available",
            "Global metric queries must match configured metric descriptors",
        )
        .expect_err("unconfigured query must fail");

        assert!(matches!(error, AppError::Validation(_)));
    }

    #[test]
    fn target_scoped_latest_empty_descriptors_do_not_fall_back_to_global_up() {
        let selected = target_scoped_selection(&[], &[], &[], 10).expect("empty descriptors");

        assert!(selected.descriptors.is_empty());
        assert!(selected.message.is_some());
    }

    fn identity_descriptor(
        metric_query_id: Option<Uuid>,
        source_type: &str,
        query_type: &str,
        name: &str,
        query: &str,
        value_type: &str,
    ) -> MonitoringMetricDescriptor {
        MonitoringMetricDescriptor {
            name: name.to_string(),
            query: query.to_string(),
            source_type: Some(source_type.to_string()),
            query_type: Some(query_type.to_string()),
            value_type: Some(value_type.to_string()),
            metric_query_id,
            ..MonitoringMetricDescriptor::default()
        }
    }

    const SHARED_QUERY_TEXT: &str = "shared.selector";

    /// Two metrics from different provider/selector identities that carry the
    /// same query text.
    fn same_text_descriptors() -> (Vec<MonitoringMetricDescriptor>, Uuid, Uuid) {
        let node_id = Uuid::from_u128(11);
        let zabbix_id = Uuid::from_u128(22);
        let descriptors = vec![
            identity_descriptor(
                Some(node_id),
                "prometheus",
                "promql",
                "Node load",
                SHARED_QUERY_TEXT,
                "number",
            ),
            identity_descriptor(
                Some(zabbix_id),
                "zabbix",
                "zabbix_item_name",
                "CPU load",
                SHARED_QUERY_TEXT,
                "number",
            ),
        ];
        (descriptors, node_id, zabbix_id)
    }

    fn history_selection(
        queries: &[String],
        metric_query_id: Option<Uuid>,
        descriptors: &[MonitoringMetricDescriptor],
    ) -> Result<LatestMetricQueries, AppError> {
        let requested_ids = metric_query_id.into_iter().collect::<Vec<_>>();
        select_latest_metric_descriptors(
            MetricDescriptorSelection {
                queries,
                metric_query_ids: &requested_ids,
                require_selected_query_text: metric_query_id.is_some(),
            },
            descriptors,
            1,
            "No metrics configured for this host",
            "Metric query is not configured for this host",
        )
    }

    #[test]
    fn latest_metric_identity_selection_keeps_same_text_metrics_apart() {
        let (mut descriptors, node_id, zabbix_id) = same_text_descriptors();
        // The same persisted metric in a list and an inspector projection must
        // collapse; a different metric sharing the query text must not.
        let mut inspector_copy = descriptors[0].clone();
        inspector_copy.label = Some("Node load inspector".to_string());
        descriptors.push(inspector_copy);

        let selected = target_scoped_selection(&[], &[node_id, zabbix_id], &descriptors, 2)
            .expect("both persistent identities select");
        assert_eq!(selected.descriptors.len(), 2);
        assert_eq!(selected.descriptors[0].metric_query_id, Some(node_id));
        assert_eq!(selected.descriptors[1].metric_query_id, Some(zabbix_id));

        let error = target_scoped_selection(&[SHARED_QUERY_TEXT.to_string()], &[], &descriptors, 2)
            .expect_err("text-only selection across distinct identities must fail");
        assert!(matches!(
            error,
            AppError::Validation(message) if message == METRIC_QUERY_AMBIGUOUS_MESSAGE
        ));

        let unknown_id = Uuid::from_u128(99);
        let error = target_scoped_selection(&[], &[unknown_id], &descriptors, 2)
            .expect_err("an unknown persistent id must not fall back to text");
        assert!(matches!(error, AppError::Validation(_)));

        let all = target_scoped_selection(&[], &[], &descriptors, 10).expect("all configured");
        assert_eq!(
            all.descriptors.len(),
            2,
            "the list/inspector projection collapses by canonical identity"
        );
    }

    #[test]
    fn latest_selection_keeps_both_persistent_and_unpersisted_requests() {
        let (mut descriptors, node_id, _) = same_text_descriptors();
        descriptors.push(identity_descriptor(
            None,
            "zabbix",
            "zabbix_item_key",
            "Custom metric",
            "custom.key",
            "number",
        ));
        let queries = vec!["custom.key".to_owned()];
        let selected = target_scoped_selection(&queries, &[node_id], &descriptors, 2)
            .expect("both selection kinds are preserved");
        assert_eq!(selected.descriptors.len(), 2);
        assert_eq!(selected.descriptors[0].metric_query_id, Some(node_id));
        assert_eq!(selected.descriptors[1].query, "custom.key");
        assert!(target_scoped_selection(&queries, &[node_id], &descriptors, 1).is_err());
        let single = vec![descriptors[0].clone()];
        let duplicate = target_scoped_selection(
            &[SHARED_QUERY_TEXT.to_owned()],
            &[node_id, node_id],
            &single,
            1,
        )
        .expect("a repeated selection does not consume extra budget");
        assert_eq!(duplicate.descriptors.len(), 1);
        assert!(history_selection(&[], Some(node_id), &descriptors).is_err());
    }

    #[test]
    fn history_identity_selection_requires_the_assigned_descriptor() {
        let (descriptors, node_id, zabbix_id) = same_text_descriptors();

        let selected = history_selection(
            &[SHARED_QUERY_TEXT.to_string()],
            Some(node_id),
            &descriptors,
        )
        .expect("the persistent id selects its own descriptor");
        assert_eq!(selected.descriptors.len(), 1);
        assert_eq!(selected.descriptors[0].metric_query_id, Some(node_id));
        assert_eq!(
            selected.descriptors[0].source_type.as_deref(),
            Some("prometheus")
        );

        let selected = history_selection(
            &[SHARED_QUERY_TEXT.to_string()],
            Some(zabbix_id),
            &descriptors,
        )
        .expect("the other persistent id selects the other descriptor");
        assert_eq!(selected.descriptors[0].metric_query_id, Some(zabbix_id));
        assert_eq!(
            selected.descriptors[0].query_type.as_deref(),
            Some("zabbix_item_name")
        );

        let unknown_id = Uuid::from_u128(99);
        let error = history_selection(
            &[SHARED_QUERY_TEXT.to_string()],
            Some(unknown_id),
            &descriptors,
        )
        .expect_err("an unknown id must fail instead of using the text");
        assert!(matches!(
            error,
            AppError::Validation(message)
                if message == "Metric query is not configured for this host"
        ));

        let error = history_selection(
            &["another.selector".to_string()],
            Some(node_id),
            &descriptors,
        )
        .expect_err("text that does not name the selected id must fail");
        assert!(matches!(
            error,
            AppError::Validation(message)
                if message == "Metric query text does not match the selected metric query id"
        ));

        let error = history_selection(&[SHARED_QUERY_TEXT.to_string()], None, &descriptors)
            .expect_err("text-only history selection must not pick one of two identities");
        assert!(matches!(
            error,
            AppError::Validation(message) if message == METRIC_QUERY_AMBIGUOUS_MESSAGE
        ));
    }

    #[test]
    fn metric_identity_families_separate_providers_and_selectors() {
        let prometheus = identity_descriptor(None, "prometheus", "promql", "Load", "up", "number");
        let victoriametrics =
            identity_descriptor(None, "victoriametrics", "promql", "Load", "up", "number");
        assert_eq!(
            metric_descriptor_identity(&prometheus),
            metric_descriptor_identity(&victoriametrics),
            "Prometheus-compatible providers are one expression family"
        );

        let by_name =
            identity_descriptor(None, "zabbix", "zabbix_item_name", "Load", "up", "number");
        let by_key = identity_descriptor(None, "zabbix", "zabbix_item_key", "Load", "up", "number");
        assert_ne!(
            metric_descriptor_identity(&by_name),
            metric_descriptor_identity(&by_key),
            "Zabbix selector types are distinct metric identities"
        );

        let persistent = identity_descriptor(
            Some(Uuid::from_u128(7)),
            "prometheus",
            "promql",
            "Load",
            "up",
            "number",
        );
        let mut renamed = persistent.clone();
        renamed.name = "Renamed".to_string();
        assert_eq!(
            metric_descriptor_identity(&persistent),
            metric_descriptor_identity(&renamed),
            "the persistent metric id owns the identity"
        );
    }

    #[test]
    fn latest_and_history_query_params_carry_metric_query_id() {
        let node_id = Uuid::from_u128(11);
        let zabbix_id = Uuid::from_u128(22);
        let latest = discovery::parse_latest_metrics_query(Some(format!(
            "query=up&metric_query_id={node_id}&metric_query_id={zabbix_id}&metric_query_id={node_id}"
        )))
        .expect("latest query parses");
        assert_eq!(latest.query, vec!["up".to_string()]);
        assert_eq!(latest.metric_query_id, vec![node_id, zabbix_id]);

        let history = history::parse_metric_history_query(Some(format!(
            "target_id={}&query=up&metric_query_id={node_id}&start=1&end=2",
            Uuid::from_u128(33)
        )))
        .expect("history query parses");
        assert_eq!(history.metric_query_id, Some(node_id));

        let error =
            discovery::parse_latest_metrics_query(Some("metric_query_id=not-a-uuid".to_string()))
                .expect_err("a malformed persistent id must fail closed");
        assert!(matches!(error, AppError::Validation(_)));
    }

    fn metric_query_payload(
        source_type: &str,
        query_type: &str,
        query: &str,
    ) -> MetricQueryRequest {
        MetricQueryRequest {
            exporter_id: None,
            source_type: Some(source_type.to_string()),
            query_type: Some(query_type.to_string()),
            value_type: Some("number".to_string()),
            widget_type: Some("stat".to_string()),
            name: "CPU Busy".to_string(),
            slug: "cpu-busy".to_string(),
            label: Some("CPU busy".to_string()),
            query: query.to_string(),
            unit: Some("%".to_string()),
            description: None,
            default_show_in_inspector: Some(true),
            default_show_in_list: false,
            sort_order: Some(10),
            options: Some(serde_json::json!({})),
            enabled: Some(true),
            category: None,
            semantic: None,
        }
    }

    fn query_source_payload(query_url: &str) -> QuerySourceRequest {
        QuerySourceRequest {
            name: "VictoriaMetrics".to_string(),
            slug: "victoriametrics".to_string(),
            source_type: Some("victoriametrics".to_string()),
            query_url: query_url.to_string(),
            credential_ref: None,
            timeout_ms: Some(3000),
            options: Some(serde_json::json!({})),
            enabled: Some(true),
        }
    }

    #[test]
    fn query_source_validation_rejects_local_and_metadata_targets() {
        for url in [
            "http://127.0.0.1:8428/api/v1/query",
            "http://localhost:8428/api/v1/query",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]:8428/api/v1/query",
            "http://[::ffff:127.0.0.1]:8428/api/v1/query",
            "http://[::ffff:169.254.169.254]/latest/meta-data",
            "file:///tmp/metrics",
        ] {
            assert!(
                matches!(
                    validate_query_source(query_source_payload(url)),
                    Err(AppError::Validation(_))
                ),
                "{url} should be rejected"
            );
        }
    }

    #[test]
    fn query_source_validation_allows_named_monitoring_backends() {
        for url in [
            "http://victoriametrics:8428/api/v1/query",
            "https://victoria.piping.space/api/v1/query",
            "https://zabbix.example/api_jsonrpc.php",
        ] {
            assert!(
                validate_query_source(query_source_payload(url)).is_ok(),
                "{url} should be accepted"
            );
        }
    }

    #[test]
    fn metric_query_validation_accepts_compatible_query_types() {
        assert!(
            validate_metric_query(metric_query_payload(
                "prometheus",
                "promql",
                r#"up{piping_host_name="$host"}"#
            ))
            .is_ok()
        );
        assert!(
            validate_metric_query(metric_query_payload(
                "victoriametrics",
                "promql",
                r#"up{piping_host_name="$host"}"#
            ))
            .is_ok()
        );
        assert!(
            validate_metric_query(metric_query_payload(
                "zabbix",
                "zabbix_item_key",
                "system.cpu.load[percpu,avg1]"
            ))
            .is_ok()
        );
    }

    #[test]
    fn metric_query_validation_rejects_incompatible_query_types() {
        assert!(matches!(
            validate_metric_query(metric_query_payload(
                "prometheus",
                "zabbix_item_key",
                "agent.ping"
            )),
            Err(AppError::Validation(_))
        ));
        assert!(matches!(
            validate_metric_query(metric_query_payload(
                "zabbix",
                "promql",
                r#"up{piping_host_name="$host"}"#
            )),
            Err(AppError::Validation(_))
        ));
    }

    #[test]
    fn metric_query_validation_preserves_query_case() {
        let query = r#"SomeMetricName{LabelName="ProdHostA",job="node"}"#;
        let validated = validate_metric_query(metric_query_payload("prometheus", "promql", query))
            .expect("valid metric query");

        assert_eq!(validated.query, query);
    }

    #[test]
    fn metric_history_query_parser_decodes_all_fields_and_uses_last_query() {
        let host_id = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        let query = parse_metric_history_query(Some(format!(
            "target_id={host_id}&query=old&query=rate%28up%5B5m%5D%29&start=10.5&end=70.5&step=15"
        )))
        .expect("history query");

        assert_eq!(query.target_id, host_id);
        assert_eq!(query.query, "rate(up[5m])");
        assert_eq!(query.start, 10.5);
        assert_eq!(query.end, 70.5);
        assert_eq!(query.step, Some(15));
    }

    #[test]
    fn metric_history_query_parser_rejects_missing_required_query() {
        let host_id = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        let error = parse_metric_history_query(Some(format!(
            "target_id={host_id}&query=%20%20&start=10&end=20"
        )))
        .expect_err("blank query must be rejected");

        assert!(matches!(
            error,
            AppError::Validation(message)
                if message == "Query parameter `query` is required"
        ));
    }

    #[test]
    fn metric_history_query_parser_rejects_negative_step_for_unsigned_field() {
        let host_id = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        let error = parse_metric_history_query(Some(format!(
            "target_id={host_id}&query=up&start=10&end=20&step=-1"
        )))
        .expect_err("negative step must be rejected");

        assert!(matches!(
            error,
            AppError::Validation(message)
                if message == "Query parameter `step` has an invalid value"
        ));
    }

    // ─────────────────────────────────────────────────────────────────────
    // prometheus_range_url
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn prometheus_range_url_replaces_query_suffix() {
        assert_eq!(
            prometheus_range_url("http://vm:9090/api/v1/query"),
            "http://vm:9090/api/v1/query_range"
        );
    }

    #[test]
    fn prometheus_range_url_keeps_existing_range_suffix() {
        assert_eq!(
            prometheus_range_url("http://vm:9090/api/v1/query_range"),
            "http://vm:9090/api/v1/query_range"
        );
    }

    #[test]
    fn prometheus_range_url_appends_to_bare_base() {
        assert_eq!(
            prometheus_range_url("http://vm:9090"),
            "http://vm:9090/api/v1/query_range"
        );
    }

    #[test]
    fn prometheus_range_url_strips_trailing_slash_before_appending() {
        assert_eq!(
            prometheus_range_url("http://vm:9090/"),
            "http://vm:9090/api/v1/query_range"
        );
    }

    #[test]
    fn prometheus_range_request_url_encodes_query_and_numeric_bounds() {
        let url = prometheus_range_request_url(
            "https://vm.example/api/v1/query?tenant=core",
            "rate(node_cpu_seconds_total{instance=\"db-01:9100\"}[5m])",
            10.5,
            70.5,
            15,
        )
        .expect("range URL");

        assert_eq!(url.path(), "/api/v1/query_range");
        assert_eq!(
            url.query_pairs().collect::<Vec<_>>(),
            vec![
                ("tenant".into(), "core".into()),
                (
                    "query".into(),
                    "rate(node_cpu_seconds_total{instance=\"db-01:9100\"}[5m])".into(),
                ),
                ("start".into(), "10.5".into()),
                ("end".into(), "70.5".into()),
                ("step".into(), "15".into()),
            ]
        );
    }

    #[test]
    fn prometheus_range_response_surfaces_provider_error_and_http_status() {
        let provider_body = serde_json::to_vec(&serde_json::json!({
            "status": "error",
            "error": "storage unavailable"
        }))
        .unwrap();
        assert_eq!(
            decode_prometheus_range_response(StatusCode::SERVICE_UNAVAILABLE, &provider_body)
                .unwrap_err(),
            "storage unavailable"
        );

        let fallback_body = serde_json::to_vec(&serde_json::json!({ "status": "error" })).unwrap();
        assert_eq!(
            decode_prometheus_range_response(StatusCode::BAD_GATEWAY, &fallback_body).unwrap_err(),
            "HTTP 502 Bad Gateway"
        );
    }

    #[test]
    fn prometheus_range_response_rejects_malformed_json() {
        let error = decode_prometheus_range_response(StatusCode::OK, br#"{"status":]"#)
            .expect_err("malformed response must be rejected");

        assert!(!error.is_empty());
    }

    #[test]
    fn zabbix_history_params_parse_value_type_and_request_truncation_sentinel() {
        let params = zabbix_history_params(
            &serde_json::json!({ "itemid": "1001", "value_type": " 3 " }),
            10.9,
            70.9,
            100,
        )
        .expect("history params");

        assert_eq!(
            params,
            serde_json::json!({
                "output": "extend",
                "history": 3,
                "itemids": ["1001"],
                "time_from": 10,
                "time_till": 70,
                "sortfield": "clock",
                "sortorder": "ASC",
                "limit": 401,
            })
        );
    }

    #[test]
    fn zabbix_history_params_default_bad_value_type_and_saturate_limit() {
        let params = zabbix_history_params(
            &serde_json::json!({ "itemid": "1001", "value_type": "bad" }),
            0.0,
            1.0,
            usize::MAX,
        )
        .expect("history params");

        assert_eq!(params["history"], 0);
        assert_eq!(params["limit"], serde_json::json!(usize::MAX));
    }

    #[test]
    fn zabbix_history_params_reject_item_without_id() {
        let error = zabbix_history_params(&serde_json::json!({}), 0.0, 1.0, 100)
            .expect_err("item id is required");

        assert_eq!(error, "Zabbix item did not include an itemid");
    }

    // ─────────────────────────────────────────────────────────────────────
    // parse_prometheus_range_matrix
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn parse_prometheus_range_matrix_extracts_series() {
        let prom_json = serde_json::json!({
            "status": "success",
            "data": {
                "resultType": "matrix",
                "result": [
                    {
                        "metric": {"__name__": "up", "job": "node"},
                        "values": [[1_718_000_000.0, "1"], [1_718_000_060.0, "0"]]
                    }
                ]
            }
        });

        let series = parse_prometheus_range_matrix(&prom_json);
        assert_eq!(series.len(), 1);
        assert_eq!(
            series[0].labels.get("job").map(String::as_str),
            Some("node")
        );
        assert_eq!(series[0].points.len(), 2);
    }

    #[test]
    fn parse_prometheus_range_matrix_empty_result() {
        let prom_json = serde_json::json!({
            "status": "success",
            "data": { "resultType": "matrix", "result": [] }
        });
        let series = parse_prometheus_range_matrix(&prom_json);
        assert!(series.is_empty());
    }

    #[test]
    fn parse_prometheus_range_matrix_for_host_scopes_fleet_query() {
        let host = discovery_host();
        let host_id = host.host_id.to_string();
        let other_host_id = Uuid::new_v4().to_string();
        let prom_json = serde_json::json!({
            "status": "success",
            "data": {
                "resultType": "matrix",
                "result": [
                    {
                        "metric": {
                            "piping_target_id": other_host_id,
                            "interface": "eth0"
                        },
                        "values": [[1_718_000_000.0, "0"]]
                    },
                    {
                        "metric": {
                            "piping_target_id": host_id,
                            "interface": "eth0"
                        },
                        "values": [[1_718_000_000.0, "1"]]
                    },
                    {
                        "metric": {
                            "piping_target_id": host_id,
                            "interface": "eth1"
                        },
                        "values": [[1_718_000_000.0, "1"]]
                    }
                ]
            }
        });
        let source = ResolvedMetricQuerySource {
            source_type: "prometheus".to_string(),
            query_url: "https://monitoring.example/api/v1/query".to_string(),
            query_source_id: None,
            token: None,
            info: LatestMetricSourceInfo {
                name: Some("Prometheus".to_string()),
                source_type: Some("prometheus".to_string()),
                configured_from: "monitoring_domain".to_string(),
                query_url: "https://monitoring.example/api/v1/query".to_string(),
                credential_ref: None,
            },
            timeout_ms: 5_000,
            options: serde_json::json!({}),
            pinned_resolution: None,
        };

        let series = parse_prometheus_range_matrix_for_host(prom_json, &source, &host, "up");

        assert_eq!(series.len(), 2);
        assert!(series.iter().all(|item| {
            item.labels.get("piping_target_id").map(String::as_str) == Some(host_id.as_str())
        }));
        assert_eq!(
            series
                .iter()
                .filter_map(|item| item.labels.get("interface").map(String::as_str))
                .collect::<Vec<_>>(),
            vec!["eth0", "eth1"]
        );
    }

    // ─────────────────────────────────────────────────────────────────────
    // parse_zabbix_history
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn parse_zabbix_history_maps_rows_to_single_series() {
        // Zabbix emits clock and value as strings.
        let history = serde_json::json!([
            { "itemid": "1001", "clock": "1718000000", "value": "0.5", "ns": "0" },
            { "itemid": "1001", "clock": "1718000060", "value": "0.7", "ns": "0" },
        ]);

        let host = discovery_host();
        let series = parse_zabbix_history(&history, &host, HISTORY_MAX_POINTS as usize)
            .expect("complete Zabbix history");

        assert_eq!(series.len(), 1);
        let series = &series[0];
        assert_eq!(series.points.len(), 2);
        // Same [timestamp, "value"] pair shape Prometheus yields: numeric clock,
        // string value.
        assert_eq!(
            series.points[0],
            serde_json::json!([1_718_000_000.0, "0.5"])
        );
        assert_eq!(
            series.points[1],
            serde_json::json!([1_718_000_060.0, "0.7"])
        );
        assert_eq!(
            series.labels.get("piping_host_id").map(String::as_str),
            Some(host.host_id.to_string().as_str())
        );
        assert_eq!(
            series.labels.get("piping_host_name").map(String::as_str),
            Some(host.host_name.as_str())
        );
    }

    #[test]
    fn parse_zabbix_history_rejects_non_array_response() {
        let host = discovery_host();
        let error = parse_zabbix_history(
            &serde_json::json!({ "error": "boom" }),
            &host,
            HISTORY_MAX_POINTS as usize,
        )
        .expect_err("malformed response must not look like empty history");
        assert_eq!(error, "Zabbix history response was not an array");
    }

    #[test]
    fn parse_zabbix_history_empty_array_yields_empty() {
        let host = discovery_host();
        let series =
            parse_zabbix_history(&serde_json::json!([]), &host, HISTORY_MAX_POINTS as usize)
                .expect("empty array is complete history");
        assert!(series.is_empty());
    }

    #[test]
    fn parse_zabbix_history_rejects_truncated_window() {
        let history = Value::Array(
            (0..9)
                .map(|clock| {
                    serde_json::json!({
                        "clock": clock.to_string(),
                        "value": clock.to_string(),
                    })
                })
                .collect(),
        );

        let error = parse_zabbix_history(&history, &discovery_host(), 2)
            .expect_err("fetch-budget sentinel must reveal truncation");

        assert_eq!(
            error,
            "Zabbix history exceeds the 8-sample fetch budget; the requested time window could not be returned completely"
        );
    }

    #[test]
    fn parse_zabbix_history_skips_malformed_rows_before_downsampling() {
        let history = serde_json::json!([
            { "clock": "bad", "value": "discard" },
            { "clock": "10", "value": 7 },
            { "clock": "20", "value": "keep-first" },
            { "clock": "30", "value": "keep-last" },
        ]);

        let series = parse_zabbix_history(&history, &discovery_host(), 2)
            .expect("malformed rows are skipped within a complete response");

        assert_eq!(series.len(), 1);
        assert_eq!(
            series[0].points,
            vec![
                serde_json::json!([20.0, "keep-first"]),
                serde_json::json!([30.0, "keep-last"]),
            ]
        );
    }

    #[test]
    fn downsample_points_keeps_first_and_last_within_budget() {
        let points: Vec<Value> = (0..10)
            .map(|i| serde_json::json!([f64::from(i), i.to_string()]))
            .collect();
        let sampled = downsample_points(points, 4);
        assert_eq!(sampled.len(), 4);
        assert_eq!(sampled[0], serde_json::json!([0.0, "0"]));
        assert_eq!(sampled[3], serde_json::json!([9.0, "9"]));
    }

    #[test]
    fn downsample_points_passthrough_when_within_budget() {
        let points: Vec<Value> = (0..3)
            .map(|i| serde_json::json!([f64::from(i), i.to_string()]))
            .collect();
        let sampled = downsample_points(points.clone(), 100);
        assert_eq!(sampled, points);
    }

    #[test]
    fn downsample_points_with_one_slot_keeps_the_first_sample() {
        let points: Vec<Value> = (0..3)
            .map(|i| serde_json::json!([f64::from(i), i.to_string()]))
            .collect();

        assert_eq!(
            downsample_points(points, 1),
            vec![serde_json::json!([0.0, "0"])]
        );
    }

    // ─────────────────────────────────────────────────────────────────────
    // Guardrail: step clamping
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn history_step_clamp_raises_step_to_fit_budget() {
        let end = HISTORY_MAX_POINTS as f64 * 60.0;
        let window = metric_history_window(0.0, end, Some(1)).expect("valid history window");

        assert_eq!(window.step, 60);
        assert_eq!(
            window.clamp_message.as_deref(),
            Some("Step was auto-raised from 1s to 60s to stay within the 11000-point budget")
        );
    }

    #[test]
    fn history_step_no_clamp_when_already_large_enough() {
        let window = metric_history_window(0.0, 3600.0, Some(60)).expect("valid history window");

        assert_eq!(window.step, 60);
        assert!(window.clamp_message.is_none());
    }

    #[test]
    fn history_window_rejects_equal_and_reversed_bounds() {
        for (start, end) in [(10.0, 10.0), (11.0, 10.0)] {
            let error = metric_history_window(start, end, None)
                .expect_err("non-increasing bounds must be rejected");
            assert!(matches!(
                error,
                AppError::Validation(message) if message == "`start` must be less than `end`"
            ));
        }
    }

    #[test]
    fn history_window_accepts_exact_max_range_and_rejects_one_second_more() {
        let boundary = metric_history_window(0.0, HISTORY_MAX_RANGE_SECS, None)
            .expect("exact 31-day boundary is valid");
        assert!(boundary.step >= HISTORY_MIN_STEP_SECS);

        let error = metric_history_window(0.0, HISTORY_MAX_RANGE_SECS + 1.0, None)
            .expect_err("range above the 31-day boundary must be rejected");
        assert!(matches!(error, AppError::Validation(_)));
    }

    #[test]
    fn history_window_rejects_zero_step() {
        let error =
            metric_history_window(0.0, 60.0, Some(0)).expect_err("zero step must be rejected");

        assert!(matches!(
            error,
            AppError::Validation(message) if message == "`step` must be at least 1s"
        ));
    }

    // --- Preset apply + quick-start helpers ---

    #[test]
    fn quick_start_slug_lowercases_and_collapses_separators() {
        assert_eq!(derive_quick_start_slug("My Prom!! Stack"), "my-prom-stack");
        assert_eq!(derive_quick_start_slug("___"), "quick-start");
        assert_eq!(derive_quick_start_slug("Already-slug"), "already-slug");
    }

    #[test]
    fn quick_start_slug_truncates_to_column_budget() {
        let long = "a".repeat(200);
        let slug = derive_quick_start_slug(&long);
        assert!(slug.len() <= 96, "slug must fit varchar(128) headroom");
        assert!(!slug.ends_with('-'));
    }

    #[test]
    fn quick_start_name_strips_scheme_and_keeps_host() {
        assert_eq!(
            derive_quick_start_name("https://vm.example/select/0/prometheus", "victoriametrics"),
            "victoriametrics vm.example"
        );
        assert_eq!(
            derive_quick_start_name("http://", "prometheus"),
            "prometheus quick-start"
        );
    }

    #[test]
    fn query_source_credentials_require_canonical_uuid_text_at_both_request_boundaries() {
        let credential_id =
            Uuid::parse_str("abcdefab-cdef-4abc-8def-abcdefabcdef").expect("valid UUID");
        let canonical = credential_id.to_string();
        let uppercase = canonical.to_ascii_uppercase();
        assert_ne!(
            uppercase, canonical,
            "fixture must exercise UUID case rejection"
        );
        let query_source_payload = |credential_ref: String| {
            serde_json::json!({
                "name": "VictoriaMetrics",
                "slug": "victoriametrics",
                "query_url": "https://vm.example/api/v1/query",
                "credential_ref": credential_ref,
            })
        };
        let quick_start_payload = |credential_ref: String| {
            serde_json::json!({
                "query_url": "https://vm.example/api/v1/query",
                "source_type": "victoriametrics",
                "credential_ref": credential_ref,
            })
        };

        let query_source: QuerySourceRequest =
            serde_json::from_value(query_source_payload(canonical.clone()))
                .expect("canonical query-source UUID must deserialize");
        assert_eq!(query_source.credential_ref, Some(credential_id));
        let quick_start: MonitoringQuickStartRequest =
            serde_json::from_value(quick_start_payload(canonical.clone()))
                .expect("canonical quick-start UUID must deserialize");
        assert_eq!(quick_start.credential_ref, Some(credential_id));

        for non_canonical in [
            credential_id.simple().to_string(),
            format!("{{{canonical}}}"),
            format!("urn:uuid:{canonical}"),
            uppercase,
        ] {
            assert!(
                serde_json::from_value::<QuerySourceRequest>(query_source_payload(
                    non_canonical.clone()
                ))
                .is_err(),
                "query-source API must reject non-canonical UUID `{non_canonical}`",
            );
            assert!(
                serde_json::from_value::<MonitoringQuickStartRequest>(quick_start_payload(
                    non_canonical.clone()
                ))
                .is_err(),
                "quick-start API must reject non-canonical UUID `{non_canonical}`",
            );
        }
    }

    #[test]
    fn preset_lookup_recognises_built_in_exporter_slugs() {
        for slug in ["node", "docker", "postgres"] {
            let preset = presets::find_preset_by_exporter_slug(slug)
                .expect("built-in preset exists for known exporter slugs");
            assert_eq!(preset.exporter_slug, slug);
            assert!(!preset.queries.is_empty(), "presets must carry queries");
            assert!(
                preset.set_slug.starts_with("preset-"),
                "preset set_slug must be name-spaced under `preset-`"
            );
        }
        assert!(presets::find_preset_by_exporter_slug("unknown").is_none());
    }

    #[test]
    fn preset_quick_start_request_round_trip_with_minimal_payload() {
        let payload: MonitoringQuickStartRequest = serde_json::from_value(serde_json::json!({
            "query_url": "https://vm.example/select/0/prometheus",
            "source_type": "prometheus",
        }))
        .expect("minimal quick-start payload deserialises");
        assert_eq!(payload.source_type, "prometheus");
        assert!(payload.scope_type.is_none());
        assert!(payload.preset_slug.is_none());
    }

    #[test]
    fn quick_start_slug_distinguishes_same_host_different_path() {
        // Folding source_type + URL into the slug avoids silently overwriting
        // an existing same-host source when the operator quick-starts a
        // different vmselect tenant or query endpoint on the same node.
        let a = derive_quick_start_slug(&format!(
            "{src} {url}",
            src = "victoriametrics",
            url = "https://vm.example/select/0/prometheus"
        ));
        let b = derive_quick_start_slug(&format!(
            "{src} {url}",
            src = "victoriametrics",
            url = "https://vm.example/select/1/prometheus"
        ));
        assert_ne!(
            a, b,
            "same host but different path must produce distinct slugs"
        );
    }

    // ────────────────────────────────────────────────────────────────────
    // Display-config validator: rejects nonsense option payloads at
    // request boundary. Covers feature #4.
    // ────────────────────────────────────────────────────────────────────

    #[test]
    fn display_options_validator_accepts_empty_or_missing_display_block() {
        let empty = serde_json::json!({});
        assert!(validate_display_options("options", &empty).is_ok());
        let no_display = serde_json::json!({"unrelated": 1});
        assert!(validate_display_options("options", &no_display).is_ok());
        let empty_display = serde_json::json!({"display": {}});
        assert!(validate_display_options("options", &empty_display).is_ok());
    }

    #[test]
    fn display_options_validator_rejects_unknown_mode() {
        let options = serde_json::json!({
            "display": {"status": {"mode": "doom"}}
        });
        let err = validate_display_options("options", &options).unwrap_err();
        let AppError::Validation(message) = err else {
            panic!("expected validation error");
        };
        assert!(
            message.contains("options.display.status.mode must be one of"),
            "{message}"
        );
    }

    #[test]
    fn display_options_validator_rejects_numeric_mode_with_state_threshold() {
        let options = serde_json::json!({
            "display": {"status": {"mode": "numeric", "warning": ["down"], "critical": 90}}
        });
        let err = validate_display_options("options", &options).unwrap_err();
        let AppError::Validation(message) = err else {
            panic!("expected validation error");
        };
        assert!(message.contains("warning must be a number"), "{message}");
    }

    #[test]
    fn display_options_validator_rejects_warning_greater_than_critical_higher_is_worse() {
        let options = serde_json::json!({
            "display": {
                "status": {
                    "mode": "numeric",
                    "direction": "higher_is_worse",
                    "warning": 95,
                    "critical": 90
                }
            }
        });
        let err = validate_display_options("options", &options).unwrap_err();
        let AppError::Validation(message) = err else {
            panic!("expected validation error");
        };
        assert!(message.contains("warning"), "{message}");
        assert!(message.contains("critical"), "{message}");
    }

    #[test]
    fn display_options_validator_rejects_warning_less_than_critical_lower_is_worse() {
        let options = serde_json::json!({
            "display": {
                "status": {
                    "mode": "numeric",
                    "direction": "lower_is_worse",
                    "warning": 10,
                    "critical": 20
                }
            }
        });
        let err = validate_display_options("options", &options).unwrap_err();
        let AppError::Validation(message) = err else {
            panic!("expected validation error");
        };
        assert!(message.contains("lower_is_worse"), "{message}");
    }

    #[test]
    fn display_options_validator_rejects_warning_equal_to_critical_higher_is_worse() {
        // Strict inequality: `warning == critical` is a no-trip rule that the
        // FE editor also rejects (thresholdValue.ts). Both validators must
        // agree, otherwise an operator can save a rule from one surface
        // (admin CLI / API) that the FE editor refuses to re-open.
        let options = serde_json::json!({
            "display": {
                "status": {
                    "mode": "numeric",
                    "direction": "higher_is_worse",
                    "warning": 90,
                    "critical": 90
                }
            }
        });
        let err = validate_display_options("options", &options).unwrap_err();
        let AppError::Validation(message) = err else {
            panic!("expected validation error");
        };
        assert!(message.contains("warning"), "{message}");
        assert!(message.contains("critical"), "{message}");
    }

    #[test]
    fn display_options_validator_rejects_warning_equal_to_critical_lower_is_worse() {
        let options = serde_json::json!({
            "display": {
                "status": {
                    "mode": "numeric",
                    "direction": "lower_is_worse",
                    "warning": 20,
                    "critical": 20
                }
            }
        });
        let err = validate_display_options("options", &options).unwrap_err();
        let AppError::Validation(message) = err else {
            panic!("expected validation error");
        };
        assert!(message.contains("lower_is_worse"), "{message}");
    }

    #[test]
    fn display_options_validator_accepts_valid_numeric_block() {
        let options = serde_json::json!({
            "display": {
                "status": {
                    "mode": "numeric",
                    "direction": "higher_is_worse",
                    "warning": 80,
                    "critical": 90
                }
            }
        });
        assert!(validate_display_options("options", &options).is_ok());
    }

    #[test]
    fn display_options_validator_rejects_duplicate_state_tokens() {
        let options = serde_json::json!({
            "display": {
                "status": {
                    "mode": "state",
                    "warning": ["pending", "Pending"],
                    "critical": ["down"]
                }
            }
        });
        let err = validate_display_options("options", &options).unwrap_err();
        let AppError::Validation(message) = err else {
            panic!("expected validation error");
        };
        assert!(message.contains("duplicate"), "{message}");
    }

    #[test]
    fn display_options_validator_accepts_state_block_with_distinct_tokens() {
        let options = serde_json::json!({
            "display": {
                "status": {
                    "mode": "state",
                    "warning": ["pending", "degraded"],
                    "critical": ["down", "error"],
                    "normal": ["up", "ok"]
                }
            }
        });
        assert!(validate_display_options("options", &options).is_ok());
    }

    #[test]
    fn validate_metric_query_rejects_payload_with_bad_display_block() {
        let mut payload = metric_query_payload("prometheus", "promql", "up");
        payload.options = Some(serde_json::json!({
            "display": {"status": {"mode": "numeric", "warning": 95, "critical": 90}}
        }));
        let err = validate_metric_query(payload).unwrap_err();
        assert!(matches!(err, AppError::Validation(_)));
    }

    // ────────────────────────────────────────────────────────────────────
    // Host-override DTO validation. Covers feature #5 boundary.
    // ────────────────────────────────────────────────────────────────────

    fn host_override_payload(options: Option<Value>) -> MetricQueryHostOverrideRequest {
        MetricQueryHostOverrideRequest {
            metric_query_id: Uuid::new_v4(),
            host_id: Uuid::new_v4(),
            label_override: Some("custom label".to_string()),
            unit_override: Some("%".to_string()),
            options_override: options,
        }
    }

    #[test]
    fn host_override_validator_accepts_null_options() {
        let input = validate_host_override(host_override_payload(None)).unwrap();
        assert!(input.options_override.is_none());
        assert_eq!(input.label_override.as_deref(), Some("custom label"));
    }

    #[test]
    fn host_override_validator_rejects_non_object_options() {
        let err =
            validate_host_override(host_override_payload(Some(serde_json::json!(42)))).unwrap_err();
        let AppError::Validation(message) = err else {
            panic!("expected validation error");
        };
        assert!(message.contains("options_override"), "{message}");
    }

    #[test]
    fn host_override_validator_rejects_bad_threshold_ordering() {
        // options_override IS the display subtree, so `{status: {…}}`
        // becomes `{display: {status: {…}}}` internally.
        let bad = serde_json::json!({
            "status": {"mode": "numeric", "warning": 95, "critical": 90}
        });
        let err = validate_host_override(host_override_payload(Some(bad))).unwrap_err();
        assert!(matches!(err, AppError::Validation(_)));
    }

    #[test]
    fn host_override_validator_accepts_valid_state_block() {
        let ok = serde_json::json!({
            "status": {"mode": "state", "critical": ["down"], "normal": ["up"]}
        });
        let input = validate_host_override(host_override_payload(Some(ok))).unwrap();
        assert!(input.options_override.is_some());
    }

    #[test]
    fn monitoring_scope_accepts_service_and_keeps_the_global_rule() {
        let service_id = Uuid::from_u128(41);
        assert_eq!(
            validate_monitoring_scope(" Service ", Some(service_id)).unwrap(),
            "service"
        );
        assert!(validate_monitoring_scope("service", None).is_err());
        assert!(validate_monitoring_scope("global", Some(service_id)).is_err());
        assert!(validate_monitoring_scope("host", Some(service_id)).is_err());
    }

    #[test]
    fn monitoring_scope_accepts_explicit_ip_address_identity() {
        let address_id = Uuid::from_u128(42);
        assert_eq!(
            validate_monitoring_scope(" IP_Address ", Some(address_id)).unwrap(),
            "ip_address"
        );
        assert!(validate_monitoring_scope("ip_address", None).is_err());
    }

    /// An `ip_address` discovery row: its own id, its own stored address, its
    /// own DNS name, family, VRF and assigned parent, plus the metrics port the
    /// assignment declares. The row's name stays empty, as the inventory read
    /// model publishes it when `dns_name` is empty, unless a test sets one.
    fn ip_address_host(ip_id: Uuid, address: &str, port: Option<u16>) -> DiscoveryHost {
        let mut host = discovery_host();
        host.host_id = ip_id;
        host.host_name = String::new();
        host.host_address = address.to_string();
        host.kind = "ip_address".to_string();
        host.service = None;
        host.ip_address = Some(DiscoveryIpAddress {
            cidr: format!("{address}/{}", if address.contains(':') { 64 } else { 24 }),
            family: if address.contains(':') { 6 } else { 4 },
            dns_name: String::new(),
            vrf_id: None,
            vrf_name: None,
            assigned_parent: Some(DiscoveryIpAddressParent {
                id: Uuid::from_u128(900),
                kind: "device".to_string(),
                name: "db-01".to_string(),
            }),
        });
        host.monitoring.scrapes = vec![MonitoringScrapeConfig {
            name: Some("node".to_string()),
            job: Some("node-exporter".to_string()),
            port,
            ..MonitoringScrapeConfig::default()
        }];
        host
    }

    fn ip_identifier_labels() -> MonitoringSdLabelGroups {
        MonitoringSdLabelGroups {
            identifiers: true,
            ..MonitoringSdLabelGroups::default()
        }
    }

    /// The rendered target is the selected record only: its own bare address,
    /// the declared port, its own VRF/family/CIDR facts, and no invented host or
    /// service identity.
    #[test]
    fn ip_address_target_is_the_selected_record_only() {
        let ip_id = Uuid::from_u128(201);
        let vrf_id = Uuid::from_u128(202);
        let tenant_id = Uuid::from_u128(203);
        let mut host = ip_address_host(ip_id, "192.0.2.10", Some(9111));
        host.tenant_id = Some(tenant_id);
        {
            let ip = host.ip_address.as_mut().expect("ip facts");
            ip.vrf_id = Some(vrf_id);
            ip.vrf_name = Some("blue".to_string());
        }
        // A stored CIDR still renders as the bare address a scrape can dial.
        host.host_address = "192.0.2.10/24".to_string();

        let targets = build_discovered_targets(vec![host.clone()], &discovery_options());
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "192.0.2.10:9111");

        let groups = build_target_groups(
            targets,
            GroupingMode::PerTarget,
            &[],
            true,
            &ip_identifier_labels(),
        );
        assert_eq!(groups.len(), 1);
        let labels = &groups[0].labels;
        assert_eq!(labels["piping_target_id"], ip_id.to_string());
        assert_eq!(labels["piping_target_kind"], "ip_address");
        assert_eq!(labels["piping_target_address"], "192.0.2.10");
        assert_eq!(labels["piping_ip_address_id"], ip_id.to_string());
        assert_eq!(labels["piping_ip_family"], "ipv4");
        assert_eq!(labels["piping_ip_cidr"], "192.0.2.10/24");
        assert_eq!(labels["piping_ip_vrf_id"], vrf_id.to_string());
        assert_eq!(labels["piping_ip_vrf"], "blue");
        assert_eq!(labels["piping_ip_port_source"], "assignment");
        // The record's own tenant is a fact; its own id is never a host id.
        assert_eq!(labels["piping_tenant_id"], tenant_id.to_string());
        assert!(
            !labels.contains_key("piping_host_id"),
            "an address id must not be published as a host id"
        );
        assert_eq!(
            labels["piping_host_name"], "",
            "an empty dns_name is no name"
        );
        assert!(
            !labels.keys().any(|key| key.starts_with("piping_service_")),
            "an address row has no service identity"
        );
        assert!(
            !labels.values().any(|value| value == "db-01"),
            "the assigned parent never becomes the address target"
        );

        // The explicit id source keeps its existing meaning and yields the
        // address's own id, never the assigned parent's.
        let mut by_id = discovery_options();
        by_id.target_source = TargetSource::Id;
        let targets = build_discovered_targets(vec![host], &by_id);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, format!("{ip_id}:9111"));
        assert!(!targets[0].target.contains("db-01"));
    }

    #[test]
    fn ipv6_address_target_is_bracketed_with_the_declared_port() {
        let host = ip_address_host(Uuid::from_u128(211), "2001:db8::5", Some(9111));
        let targets = build_discovered_targets(vec![host], &discovery_options());
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "[2001:db8::5]:9111");
        assert_eq!(targets[0].labels["piping_ip_family"], "ipv6");
        assert_eq!(targets[0].labels["piping_ip_cidr"], "2001:db8::5/64");
    }

    /// The declared metrics port is the only endpoint source; the request,
    /// configured and listener ports neither add nor replace nor remove it, and
    /// a host row keeps its existing default.
    #[test]
    fn ip_address_port_comes_only_from_the_declared_scrape() {
        let host = ip_address_host(Uuid::from_u128(221), "192.0.2.10", Some(9111));

        let mut options = discovery_options();
        options.default_port = Some(9100);
        options.with_port = true;
        let targets = build_discovered_targets(vec![host.clone()], &options);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "192.0.2.10:9111");

        // A later `with_port = false` and a different listener/query port are
        // not a source for the address endpoint.
        options.with_port = false;
        options.default_port = Some(9200);
        let targets = build_discovered_targets(vec![host], &options);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "192.0.2.10:9111");

        // Without a declared port the row has no endpoint, even though a
        // permissive host default would supply one to a device.
        let undeclared = ip_address_host(Uuid::from_u128(222), "192.0.2.10", None);
        let mut permissive = discovery_options();
        permissive.default_port = Some(9100);
        assert!(build_discovered_targets(vec![undeclared.clone()], &permissive).is_empty());
        assert_eq!(
            scrape_target_block(
                &undeclared,
                &undeclared.monitoring.scrapes[0],
                TargetSource::Address
            ),
            Some(DiscoveryTargetBlock::NoMetricsPort)
        );

        let mut device = discovery_host();
        device.monitoring.scrapes = vec![MonitoringScrapeConfig {
            name: Some("node".to_string()),
            job: Some("node-exporter".to_string()),
            ..MonitoringScrapeConfig::default()
        }];
        let targets = build_discovered_targets(vec![device], &permissive);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "10.0.0.10:9100");
    }

    /// The name source reads the record's own `dns_name`; an empty name renders
    /// nothing rather than the address or the assigned parent's hostname.
    #[test]
    fn ip_address_name_is_its_own_dns_name_and_never_a_fallback() {
        let mut options = discovery_options();
        options.target_source = TargetSource::Name;

        // The row's `host_name` has drifted; the typed record still decides.
        let mut named = ip_address_host(Uuid::from_u128(231), "192.0.2.10", Some(9111));
        named.host_name = "db-01".to_string();
        named.ip_address.as_mut().expect("ip facts").dns_name = "api.example".to_string();
        let targets = build_discovered_targets(vec![named], &options);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "api.example:9111");

        let anonymous = ip_address_host(Uuid::from_u128(232), "192.0.2.10", Some(9111));
        assert!(build_discovered_targets(vec![anonymous.clone()], &options).is_empty());
        assert_eq!(
            ip_address_target_block(
                &anonymous,
                &anonymous.monitoring.scrapes[0],
                TargetSource::Name
            ),
            Some(DiscoveryTargetBlock::NoTargetName)
        );
        // The address source still renders the same row.
        let targets = build_discovered_targets(vec![anonymous], &discovery_options());
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "192.0.2.10:9111");
    }

    /// The selected source outranks the declared port: an unnamed name source is
    /// an unknown target, and only a source that yields a target can report the
    /// missing port.
    #[test]
    fn ip_address_unknown_source_wins_over_a_missing_port() {
        let unnamed = ip_address_host(Uuid::from_u128(261), "192.0.2.10", None);
        let scrape = &unnamed.monitoring.scrapes[0];
        assert_eq!(
            ip_address_target_block(&unnamed, scrape, TargetSource::Name),
            Some(DiscoveryTargetBlock::NoTargetName),
            "no dns_name and no declared port: the target itself is unknown"
        );
        assert_eq!(
            scrape_target_block(&unnamed, scrape, TargetSource::Name)
                .map(DiscoveryTargetBlock::reason),
            Some(CoverageReason::NoTarget),
            "coverage names the unknown target, not a missing port"
        );

        let unnamed_with_port = ip_address_host(Uuid::from_u128(262), "192.0.2.10", Some(9111));
        assert_eq!(
            ip_address_target_block(
                &unnamed_with_port,
                &unnamed_with_port.monitoring.scrapes[0],
                TargetSource::Name
            ),
            Some(DiscoveryTargetBlock::NoTargetName)
        );

        let mut named = ip_address_host(Uuid::from_u128(263), "192.0.2.10", None);
        named.ip_address.as_mut().expect("ip facts").dns_name = "api.example".to_string();
        assert_eq!(
            ip_address_target_block(&named, &named.monitoring.scrapes[0], TargetSource::Name),
            Some(DiscoveryTargetBlock::NoMetricsPort),
            "a resolved name without a declared port is portless"
        );
        let mut by_name = discovery_options();
        by_name.target_source = TargetSource::Name;
        assert!(build_discovered_targets(vec![named], &by_name).is_empty());
    }

    /// A record whose stored address, family and CIDR disagree with each other
    /// is not published under the selected identity.
    #[test]
    fn ip_address_record_conflicts_fail_closed() {
        let mut wrong_family = ip_address_host(Uuid::from_u128(241), "192.0.2.10", Some(9111));
        wrong_family.ip_address.as_mut().expect("ip facts").family = 6;
        assert!(
            build_discovered_targets(vec![wrong_family.clone()], &discovery_options()).is_empty()
        );
        assert_eq!(
            ip_address_target_block(
                &wrong_family,
                &wrong_family.monitoring.scrapes[0],
                TargetSource::Address
            ),
            Some(DiscoveryTargetBlock::InvalidAddress)
        );

        let mut mismatched = ip_address_host(Uuid::from_u128(242), "192.0.2.10", Some(9111));
        mismatched.host_address = "192.0.2.11".to_string();
        assert!(
            build_discovered_targets(vec![mismatched], &discovery_options()).is_empty(),
            "an address that disagrees with the record's CIDR is not rendered"
        );

        let mut unparseable = ip_address_host(Uuid::from_u128(243), "192.0.2.10", Some(9111));
        unparseable.host_address = "db.example".to_string();
        assert!(
            build_discovered_targets(vec![unparseable], &discovery_options()).is_empty(),
            "an address row never degrades into a hostname target"
        );
    }

    /// An explicit per-scrape `target` must restate this record's own endpoint;
    /// anything else would silently replace the selected inventory identity.
    #[test]
    fn ip_address_explicit_target_must_name_the_selected_record() {
        let mut host = ip_address_host(Uuid::from_u128(251), "192.0.2.10", Some(9111));

        let mut conflicting = host.clone();
        conflicting.monitoring.scrapes[0].target = Some("198.51.100.9:9111".to_string());
        assert!(
            build_discovered_targets(vec![conflicting.clone()], &discovery_options()).is_empty()
        );
        assert_eq!(
            scrape_target_block(
                &conflicting,
                &conflicting.monitoring.scrapes[0],
                TargetSource::Address
            ),
            Some(DiscoveryTargetBlock::TargetOverrideConflict)
        );

        // A port the query/global settings cannot declare is refused the same way.
        let mut ported = host.clone();
        ported.monitoring.scrapes[0].target = Some("192.0.2.10:9200".to_string());
        assert!(build_discovered_targets(vec![ported], &discovery_options()).is_empty());

        // An override that restates the record's own endpoint is harmless, with
        // or without the declared port.
        host.monitoring.scrapes[0].target = Some("192.0.2.10:9111".to_string());
        let targets = build_discovered_targets(vec![host.clone()], &discovery_options());
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "192.0.2.10:9111");

        host.monitoring.scrapes[0].target = Some("192.0.2.10".to_string());
        let targets = build_discovered_targets(vec![host], &discovery_options());
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target, "192.0.2.10:9111");
    }

    /// The scope-target mapping is the guard's whole vocabulary: only the new
    /// address scope names an inventory record, so every older token keeps its
    /// historical shape-only validation.
    #[test]
    fn monitoring_scope_target_covers_only_the_address_scope() {
        assert_eq!(
            monitoring_scope_object_type("ip_address"),
            Some("ipam.ipaddress")
        );
        for shape_only in [
            "global",
            "site",
            "tenant",
            "role",
            "connection_target",
            "device",
            "virtual_machine",
            "vm",
            "service",
        ] {
            assert_eq!(
                monitoring_scope_object_type(shape_only),
                None,
                "`{shape_only}` keeps its shape-only scope validation"
            );
        }
    }

    /// A scope reference never tells an absent target from an unreadable one,
    /// and never rewrites a real failure.
    #[test]
    fn monitoring_scope_target_masks_absence_and_forbidden() {
        let missing = mask_monitoring_scope_target_error(AppError::NotFound(
            "Association target not found".to_string(),
        ));
        let forbidden = mask_monitoring_scope_target_error(AppError::Forbidden(
            "Access denied for inventory:10.0.0.5 / api.example".to_string(),
        ));
        let AppError::NotFound(missing_message) = &missing else {
            panic!("a missing target must answer not found");
        };
        let AppError::NotFound(forbidden_message) = &forbidden else {
            panic!("an unreadable target must not be distinguishable from a missing one");
        };
        assert_eq!(missing_message.as_str(), MONITORING_SCOPE_TARGET_NOT_FOUND);
        assert_eq!(
            forbidden_message.as_str(),
            MONITORING_SCOPE_TARGET_NOT_FOUND
        );
        for leak in ["10.0.0.5", "api.example", "inventory:"] {
            assert!(
                !forbidden_message.contains(leak),
                "the masked body must not carry `{leak}`"
            );
        }

        // Real failures keep their own variant and therefore their own status.
        assert!(matches!(
            mask_monitoring_scope_target_error(AppError::DatabaseUnavailable("pool".to_string())),
            AppError::DatabaseUnavailable(_)
        ));
        assert!(matches!(
            mask_monitoring_scope_target_error(AppError::Internal("boom".to_string())),
            AppError::Internal(_)
        ));
        assert!(matches!(
            mask_monitoring_scope_target_error(AppError::Validation("shape".to_string())),
            AppError::Validation(_)
        ));
    }

    /// The write-side projection is the stored record's own facts: the address,
    /// its family, its DNS name and its VRF, and never the assigned parent.
    #[test]
    fn ip_assignment_host_projects_only_the_stored_record() {
        let ip_id = Uuid::from_u128(290);
        let parent_id = Uuid::from_u128(291);
        let tenant_id = Uuid::from_u128(292);
        let vrf_id = Uuid::from_u128(293);
        let record = IpAddressRecord {
            id: ip_id,
            address: "2001:db8::5/64".to_string(),
            status: "active".to_string(),
            role: None,
            dns_name: "api.example".to_string(),
            description: String::new(),
            assigned_object_id: Some(parent_id),
            assigned_object_type_id: Some(Uuid::from_u128(294)),
            tenant_id: Some(tenant_id),
            vrf_id: Some(vrf_id),
            interface_name: Some("eth0".to_string()),
            tenant_name: Some("Blue".to_string()),
            vrf_name: Some("blue".to_string()),
        };

        let host = profiles::ip_assignment_host(&record);
        assert_eq!(host.host_id, ip_id);
        assert_eq!(host.kind, "ip_address");
        assert_eq!(host.host_address, "2001:db8::5/64");
        assert_eq!(host.host_name, "api.example");
        assert_eq!(host.tenant_id, Some(tenant_id));
        let facts = host.ip_address.expect("address facts");
        assert_eq!(facts.cidr, "2001:db8::5/64");
        assert_eq!(facts.family, 6);
        assert_eq!(facts.dns_name, "api.example");
        assert_eq!(facts.vrf_id, Some(vrf_id));
        assert_eq!(
            facts.assigned_parent, None,
            "a write never expands to the assigned parent"
        );
    }

    /// An address assignment whose typed read finds no record answers the same
    /// generic scope `NotFound` the access guard uses, so the write never binds
    /// an endpoint to a target that is not there; a stored record passes.
    #[test]
    fn ip_assignment_missing_record_is_the_generic_scope_not_found() {
        let missing = profiles::require_ip_assignment_record(None)
            .expect_err("an absent record must refuse the assignment");
        let AppError::NotFound(message) = missing else {
            panic!("a missing record must answer not found, not a write error");
        };
        assert_eq!(message.as_str(), MONITORING_SCOPE_TARGET_NOT_FOUND);

        let record = IpAddressRecord {
            id: Uuid::from_u128(296),
            address: "192.0.2.10/24".to_string(),
            status: "active".to_string(),
            role: None,
            dns_name: "api.example".to_string(),
            description: String::new(),
            assigned_object_id: None,
            assigned_object_type_id: None,
            tenant_id: None,
            vrf_id: None,
            interface_name: None,
            tenant_name: None,
            vrf_name: None,
        };
        let present = profiles::require_ip_assignment_record(Some(record))
            .expect("a stored record is validated");
        assert_eq!(present.id, Uuid::from_u128(296));
    }

    /// The write-side endpoint policy accepts every canonical restatement of the
    /// selected record (bare address, own DNS name, own id, each with the
    /// declared port) and refuses a foreign endpoint, so no shadow endpoint is
    /// stored behind an address identity.
    #[test]
    fn ip_assignment_target_policy_refuses_only_foreign_endpoints() {
        let ip_id = Uuid::from_u128(295);
        let mut host = ip_address_host(ip_id, "192.0.2.10", Some(9111));
        host.ip_address.as_mut().expect("ip facts").dns_name = "api.example".to_string();

        let scrape_with = |target: Option<&str>, port: Option<u16>| MonitoringScrapeConfig {
            target: target.map(str::to_string),
            port,
            ..MonitoringScrapeConfig::default()
        };

        // No explicit target never conflicts, whatever the record holds.
        assert!(!profiles::ip_assignment_target_is_foreign(
            &host,
            &scrape_with(None, Some(9111))
        ));
        for accepted in [
            "192.0.2.10".to_string(),
            "192.0.2.10:9111".to_string(),
            "api.example".to_string(),
            "api.example:9111".to_string(),
            ip_id.to_string(),
        ] {
            assert!(
                !profiles::ip_assignment_target_is_foreign(
                    &host,
                    &scrape_with(Some(&accepted), Some(9111))
                ),
                "`{accepted}` restates the selected record"
            );
        }
        for foreign in [
            "198.51.100.9",
            "198.51.100.9:9111",
            "192.0.2.10:9200",
            "other.example",
        ] {
            assert!(
                profiles::ip_assignment_target_is_foreign(
                    &host,
                    &scrape_with(Some(foreign), Some(9111))
                ),
                "`{foreign}` is a foreign endpoint"
            );
        }

        // A profile item without a declared port stays a coverage outcome
        // (`no_metrics_port`), not a write error: the profile may permit an
        // incomplete assignment.
        assert!(!profiles::ip_assignment_target_is_foreign(
            &host,
            &scrape_with(Some("198.51.100.9"), None)
        ));

        // A record that cannot be rendered publishes nothing, so a foreign
        // override cannot shadow it either: coverage explains the row.
        let mut unrenderable = ip_address_host(Uuid::from_u128(296), "192.0.2.10", Some(9111));
        let broken = unrenderable.ip_address.as_mut().expect("ip facts");
        broken.family = 6;
        assert!(!profiles::ip_assignment_target_is_foreign(
            &unrenderable,
            &scrape_with(Some("198.51.100.9"), Some(9111))
        ));
    }

    /// An address row never expands into other records: interface and tunnel
    /// sources, whose addresses belong to different objects and VRFs, render
    /// nothing under the selected address identity.
    #[test]
    fn ip_address_row_never_expands_to_interface_or_tunnel_records() {
        let mut host = ip_address_host(Uuid::from_u128(261), "192.0.2.10", Some(9111));
        host.interface_addresses = vec![DiscoveryInterfaceAddress {
            name: "eth0".to_string(),
            address: "203.0.113.7".to_string(),
            channel_address: None,
        }];
        host.tunnel_addresses = vec![DiscoveryInterfaceAddress {
            name: "tun0".to_string(),
            address: "198.51.100.7".to_string(),
            channel_address: None,
        }];

        for source in [
            TargetSource::InterfaceAddresses,
            TargetSource::TunnelAddresses,
        ] {
            let mut options = discovery_options();
            options.target_source = source;
            assert!(build_discovered_targets(vec![host.clone()], &options).is_empty());
            assert_eq!(
                ip_address_target_block(&host, &host.monitoring.scrapes[0], source),
                Some(DiscoveryTargetBlock::UnsupportedTargetSource)
            );
        }
    }

    /// The same address in two VRFs is two identities: it is never deduplicated,
    /// and the one grouping that would erase those labels is refused instead.
    #[test]
    fn same_address_in_two_vrfs_stays_two_identities() {
        let address = "192.0.2.10";
        let blue_vrf = Uuid::from_u128(281);
        let red_vrf = Uuid::from_u128(282);
        let mut blue = ip_address_host(Uuid::from_u128(271), address, Some(9111));
        {
            let ip = blue.ip_address.as_mut().expect("ip facts");
            ip.vrf_id = Some(blue_vrf);
            ip.vrf_name = Some("blue".to_string());
        }
        let mut red = ip_address_host(Uuid::from_u128(272), address, Some(9111));
        {
            let ip = red.ip_address.as_mut().expect("ip facts");
            ip.vrf_id = Some(red_vrf);
            ip.vrf_name = Some("red".to_string());
        }
        let hosts = vec![blue.clone(), red.clone()];

        let targets = build_discovered_targets(hosts.clone(), &discovery_options());
        assert_eq!(targets.len(), 2);
        assert!(
            targets
                .iter()
                .all(|target| target.target == "192.0.2.10:9111"),
            "the two records render the same dial string"
        );

        let groups = build_target_groups(
            targets,
            GroupingMode::PerTarget,
            &[],
            true,
            &MonitoringSdLabelGroups::default(),
        );
        assert_eq!(groups.len(), 2, "equal addresses never merge two records");
        let mut vrf_ids = groups
            .iter()
            .map(|group| group.labels["piping_ip_vrf_id"].clone())
            .collect::<Vec<_>>();
        vrf_ids.sort();
        assert_eq!(
            vrf_ids,
            vec![blue_vrf.to_string(), red_vrf.to_string()],
            "each group keeps its own VRF identity"
        );
        let mut ip_ids = groups
            .iter()
            .map(|group| group.labels["piping_ip_address_id"].clone())
            .collect::<Vec<_>>();
        ip_ids.sort();
        ip_ids.dedup();
        assert_eq!(ip_ids.len(), 2);

        // Field grouping keeps the two records apart through the identity labels.
        let groups = build_target_groups(
            build_discovered_targets(hosts.clone(), &discovery_options()),
            GroupingMode::ByFields,
            &[GroupByField::Kind],
            true,
            &MonitoringSdLabelGroups::default(),
        );
        assert_eq!(groups.len(), 2);

        // The grouping that strips per-target identity is refused, not merged.
        assert!(
            ensure_grouping_preserves_address_identity(GroupingMode::SingleGroup, &hosts).is_err()
        );
        assert!(
            ensure_grouping_preserves_address_identity(GroupingMode::PerTarget, &hosts).is_ok()
        );
        // Host-only fleets keep their existing SingleGroup behavior.
        assert!(
            ensure_grouping_preserves_address_identity(
                GroupingMode::SingleGroup,
                &[discovery_host()]
            )
            .is_ok()
        );

        // The same record twice is still one target.
        let groups = build_target_groups(
            build_discovered_targets(vec![blue.clone(), blue], &discovery_options()),
            GroupingMode::PerTarget,
            &[],
            true,
            &MonitoringSdLabelGroups::default(),
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].targets.len(), 1);
    }

    /// The public `kind` vocabulary is canonical, and the default targetable set
    /// now publishes explicitly assigned addresses. The host-bound pin keeps
    /// exactly its two kinds, so poller/report/metric consumers are unchanged.
    #[test]
    fn canonical_kind_and_default_selection() {
        assert_eq!(
            super::helpers::parse_kind_filter(Some("ip_address")).expect("kind"),
            Some("ip_address"),
            "the public parser names the canonical address kind"
        );
        assert_eq!(
            super::helpers::parse_kind_filter(Some("all")).expect("kind"),
            None,
            "`all` is the every-targetable-object default"
        );
        for alias in ["ip", "ips", "addresses", "ipam.ipaddress"] {
            assert!(
                super::helpers::parse_kind_filter(Some(alias)).is_err(),
                "`{alias}` must not select addresses"
            );
        }

        let all_kinds = DiscoveryHostFilters::all_kinds();
        assert!(
            all_kinds.iter().any(|kind| kind == "ip_address"),
            "the public default includes the address kind"
        );
        assert_eq!(
            all_kinds,
            vec![
                "device".to_string(),
                "virtual_machine".to_string(),
                "service".to_string(),
                "ip_address".to_string(),
            ]
        );

        let host_kinds = DiscoveryHostFilters::host_kinds();
        assert_eq!(
            host_kinds,
            vec!["device".to_string(), "virtual_machine".to_string()],
            "the host-only pin keeps exactly devices and virtual machines"
        );
        assert!(
            !host_kinds.iter().any(|kind| kind == "ip_address"),
            "a host-bound consumer never receives an address row"
        );
        assert_eq!(DiscoveryHostFilters::host_only().kinds, Some(host_kinds));
    }
}
