use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::str::FromStr;

use axum::http::{HeaderMap, header::AUTHORIZATION};

use super::{GroupByField, GroupingMode, TargetSource};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::IP_ADDRESS_DISCOVERY_KIND;

pub(super) fn normalize_metrics_path(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() {
        "/metrics".to_string()
    } else if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

pub(super) fn append_port(target: &str, port: u16) -> String {
    if target.is_empty() {
        return target.to_string();
    }

    if let Ok(ip) = IpAddr::from_str(target) {
        return match ip {
            IpAddr::V4(_) => format!("{target}:{port}"),
            IpAddr::V6(_) => format!("[{target}]:{port}"),
        };
    }

    if target.starts_with('[') && target.contains("]:") {
        return target.to_string();
    }

    if let Some((_, tail)) = target.rsplit_once(':')
        && tail.chars().all(|char| char.is_ascii_digit())
    {
        return target.to_string();
    }

    format!("{target}:{port}")
}

/// The bare address a scrape can dial, plus its family (`4` or `6`).
///
/// A stored `inet` value can arrive with its prefix length (`192.0.2.10/24`,
/// `2001:db8::5/64`). A target is the address without that prefix, so exactly
/// one numeric suffix is removed and the rest must parse as a plain IP address:
/// anything else is refused instead of being published as a hostname or an
/// endpoint this code did not verify.
pub(super) fn bare_ip_address(value: &str) -> Option<(&str, i32)> {
    let value = value.trim();
    let (bare, suffix) = match value.split_once('/') {
        Some((bare, suffix)) => (bare, Some(suffix)),
        None => (value, None),
    };
    if suffix.is_some_and(|suffix| suffix.is_empty() || !suffix.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let address = IpAddr::from_str(bare).ok()?;
    let family = if address.is_ipv4() { 4 } else { 6 };
    Some((bare, family))
}

pub(super) fn deduplicate_targets(targets: &mut Vec<String>) {
    let mut seen = HashSet::new();
    targets.retain(|target| seen.insert(target.clone()));
}

pub(super) fn stable_label_key(labels: &HashMap<String, String>) -> String {
    let mut sorted = labels.iter().collect::<Vec<_>>();
    sorted.sort_by(|left, right| left.0.cmp(right.0));
    sorted
        .into_iter()
        .map(|(key, value)| format!("{}:{key}{}:{value}", key.len(), value.len()))
        .collect::<Vec<_>>()
        .join("")
}

/// The one public `kind` vocabulary.
///
/// Each accepted token answers with the canonical discovery kind it names, or
/// `all` for the every-targetable-object default. `ip_address` is accepted only
/// in its canonical spelling: an operator selects address rows by the same token
/// the `ip_address` scope uses, and no alias can widen the set.
pub(super) fn parse_kind_filter(kind: Option<&str>) -> Result<Option<&'static str>, AppError> {
    let Some(kind) = normalize_string(kind) else {
        return Ok(None);
    };

    match kind.as_str() {
        "all" => Ok(None),
        "device" | "devices" => Ok(Some("device")),
        "virtual_machine" | "virtual-machines" | "virtual_machines" | "vm" | "vms" => {
            Ok(Some("virtual_machine"))
        }
        "service" => Ok(Some("service")),
        IP_ADDRESS_DISCOVERY_KIND => Ok(Some(IP_ADDRESS_DISCOVERY_KIND)),
        _ => Err(AppError::Validation(
            "Query parameter `kind` must be one of: all, device, virtual_machine, service, ip_address"
                .to_string(),
        )),
    }
}

pub(super) fn parse_target_source(target: Option<&str>) -> Result<TargetSource, AppError> {
    let value = normalize_string(target).unwrap_or_else(|| "address".to_string());
    match value.as_str() {
        "address" | "ip" => Ok(TargetSource::Address),
        "name" | "hostname" => Ok(TargetSource::Name),
        "id" | "uuid" => Ok(TargetSource::Id),
        "interface_addresses" | "interfaces" => Ok(TargetSource::InterfaceAddresses),
        "tunnel_addresses" | "tunnels" => Ok(TargetSource::TunnelAddresses),
        _ => Err(AppError::Validation(
            "Query parameter `target` must be one of: address, name, id, interface_addresses, tunnel_addresses"
                .to_string(),
        )),
    }
}

pub(super) fn parse_grouping_mode(group_by: Option<&str>) -> Result<GroupingMode, AppError> {
    let Some(group_by) = normalize_string(group_by) else {
        return Ok(GroupingMode::PerTarget);
    };

    if group_by == "none" || group_by == "single" || group_by == "all" {
        return Ok(GroupingMode::SingleGroup);
    }

    let fields = parse_group_fields(Some(group_by.as_str()))?;
    if fields.is_empty() {
        Ok(GroupingMode::PerTarget)
    } else {
        Ok(GroupingMode::ByFields)
    }
}

pub(super) fn parse_group_fields(group_by: Option<&str>) -> Result<Vec<GroupByField>, AppError> {
    let Some(group_by) = normalize_string(group_by) else {
        return Ok(Vec::new());
    };
    if group_by == "none" || group_by == "single" || group_by == "all" {
        return Ok(Vec::new());
    }

    group_by
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| match entry {
            "kind" => Ok(GroupByField::Kind),
            "site" => Ok(GroupByField::Site),
            "tenant" => Ok(GroupByField::Tenant),
            "role" => Ok(GroupByField::Role),
            "status" => Ok(GroupByField::Status),
            _ => Err(AppError::Validation(
                "Query parameter `group_by` supports only: kind, site, tenant, role, status"
                    .to_string(),
            )),
        })
        .collect::<Result<Vec<_>, AppError>>()
}

pub(super) fn parse_extra_labels(labels: &[String]) -> Result<HashMap<String, String>, AppError> {
    let mut parsed = HashMap::new();
    for raw in labels {
        for item in raw.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            let (key, value) = item
                .split_once('=')
                .or_else(|| item.split_once(':'))
                .ok_or_else(|| {
                    AppError::Validation(
                        "Query parameter `label` must be in `key=value` or `key:value` format"
                            .to_string(),
                    )
                })?;
            let key = key.trim();
            let value = value.trim();
            if key.is_empty() || value.is_empty() {
                return Err(AppError::Validation(
                    "Query parameter `label` must have non-empty key and value".to_string(),
                ));
            }
            if !is_valid_label_name(key) {
                return Err(AppError::Validation(format!(
                    "Invalid label name `{key}`. Prometheus label names must match [a-zA-Z_][a-zA-Z0-9_]*"
                )));
            }
            parsed.insert(key.to_string(), value.to_string());
        }
    }
    Ok(parsed)
}

pub(super) fn is_valid_label_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(char) if char == '_' || char.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|char| char == '_' || char.is_ascii_alphanumeric())
}

pub(super) fn normalize_string(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
}

pub(super) fn first_non_empty<'a>(
    primary: Option<&'a str>,
    fallback: Option<&'a str>,
) -> Option<&'a str> {
    primary
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| fallback.map(str::trim).filter(|value| !value.is_empty()))
}

pub(super) fn is_monitoring_request_authorized(
    headers: &HeaderMap,
    query_token: Option<&str>,
    configured_token: Option<&str>,
) -> bool {
    let expected = expected_monitoring_token(configured_token);
    let Some(expected) = expected else {
        // Fail-closed: with no metrics token configured, deny rather than serving
        // /metrics publicly — an empty-token default must not expose the metrics
        // endpoint to anyone. Mirrors is_service_discovery_request_authorized's
        // no-token behavior.
        return false;
    };

    monitoring_token_matches(headers, query_token, expected)
}

pub(super) fn is_service_discovery_request_authorized(
    headers: &HeaderMap,
    _query_token: Option<&str>,
    configured_token: Option<&str>,
    public_enabled: bool,
) -> bool {
    if public_enabled {
        return true;
    }

    let Some(expected) = expected_monitoring_token(configured_token) else {
        return false;
    };

    monitoring_bearer_token_matches(headers, expected)
}

fn expected_monitoring_token(configured_token: Option<&str>) -> Option<&str> {
    configured_token
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Compare a presented credential against the expected one without leaking how
/// far the match got. `==` on a secret returns as soon as two bytes differ, so
/// how long the rejection takes tells the caller how much of the prefix was
/// right.
///
/// The length check is deliberately outside the constant-time part: the length
/// of the expected value is not the secret, and `ct_eq` requires equal-length
/// slices anyway.
fn secret_eq(presented: &str, expected: &str) -> bool {
    use subtle::ConstantTimeEq;
    presented.len() == expected.len() && bool::from(presented.as_bytes().ct_eq(expected.as_bytes()))
}

fn monitoring_token_matches(
    headers: &HeaderMap,
    query_token: Option<&str>,
    expected: &str,
) -> bool {
    if query_token
        .map(str::trim)
        .is_some_and(|token| secret_eq(token, expected))
    {
        return true;
    }

    if let Some(header_token) = headers
        .get("x-piping-monitoring-token")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        && secret_eq(header_token, expected)
    {
        return true;
    }

    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(extract_bearer_token)
        .is_some_and(|token| secret_eq(token, expected))
}

fn monitoring_bearer_token_matches(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(extract_bearer_token)
        .is_some_and(|token| secret_eq(token, expected))
}

fn extract_bearer_token(header_value: &str) -> Option<&str> {
    let (scheme, token) = header_value.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        let token = token.trim();
        if token.is_empty() { None } else { Some(token) }
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue};

    use super::{
        IP_ADDRESS_DISCOVERY_KIND, append_port, bare_ip_address, extract_bearer_token,
        is_monitoring_request_authorized, is_service_discovery_request_authorized,
        is_valid_label_name, parse_extra_labels, parse_kind_filter, parse_target_source, secret_eq,
    };
    use crate::api::rest::routes::monitoring::TargetSource;

    #[test]
    fn secret_eq_accepts_only_exact_matches() {
        assert!(secret_eq("token-value", "token-value"));
        // Same length, different content.
        assert!(!secret_eq("token-valuX", "token-value"));
        // Prefix of the expected value (the short-circuit `==` failure mode).
        assert!(!secret_eq("token-val", "token-value"));
        assert!(!secret_eq("", "token-value"));
    }

    #[test]
    fn append_port_wraps_ipv6() {
        assert_eq!(append_port("2001:db8::1", 9100), "[2001:db8::1]:9100");
    }

    #[test]
    fn append_port_keeps_existing_port() {
        assert_eq!(append_port("10.0.0.10:9200", 9100), "10.0.0.10:9200");
    }

    /// A stored CIDR strips to the bare address a scrape dials, with the
    /// family the record declares; everything else is refused rather than
    /// published as an unverified endpoint.
    #[test]
    fn bare_ip_address_strips_one_cidr_suffix() {
        assert_eq!(bare_ip_address(" 192.0.2.10/24 "), Some(("192.0.2.10", 4)));
        assert_eq!(bare_ip_address("2001:db8::5"), Some(("2001:db8::5", 6)));
        assert_eq!(bare_ip_address("2001:db8::5/64"), Some(("2001:db8::5", 6)));
        for refused in [
            "",
            "192.0.2.10/",
            "192.0.2.10/24/8",
            "192.0.2.10/abc",
            "db.example",
            "192.0.2.10:9100",
        ] {
            assert_eq!(
                bare_ip_address(refused),
                None,
                "`{refused}` must be refused"
            );
        }
    }

    #[test]
    fn parse_kind_filter_understands_synonyms() {
        assert_eq!(parse_kind_filter(Some("all")).expect("kind"), None);
        assert_eq!(
            parse_kind_filter(Some("devices")).expect("kind"),
            Some("device")
        );
        assert_eq!(
            parse_kind_filter(Some("vms")).expect("kind"),
            Some("virtual_machine")
        );
        assert_eq!(
            parse_kind_filter(Some(" Service ")).expect("kind"),
            Some("service")
        );
        // The address kind is the one canonical token the `ip_address` scope
        // already uses; nothing widens or renames it.
        assert_eq!(
            parse_kind_filter(Some(" ip_address ")).expect("kind"),
            Some(IP_ADDRESS_DISCOVERY_KIND)
        );
    }

    /// An unknown or unavailable kind stays a client error: it must never fall
    /// back to the host-only or the service-inclusive set.
    #[test]
    fn parse_kind_filter_rejects_unknown_kinds() {
        for kind in [
            "host",
            "services",
            "fhrpgroup",
            "ipam.service",
            "ip",
            "ips",
            "address",
            "ipam.ipaddress",
            "",
        ] {
            let result = parse_kind_filter(Some(kind));
            if kind.is_empty() {
                assert_eq!(result.expect("empty kind is absent"), None);
                continue;
            }
            assert!(result.is_err(), "`{kind}` must be rejected");
        }
    }

    #[test]
    fn parse_target_source_understands_synonyms() {
        assert_eq!(
            parse_target_source(Some("hostname")).expect("target"),
            TargetSource::Name
        );
        assert_eq!(
            parse_target_source(Some("uuid")).expect("target"),
            TargetSource::Id
        );
        assert_eq!(
            parse_target_source(Some("interfaces")).expect("target"),
            TargetSource::InterfaceAddresses
        );
        assert_eq!(
            parse_target_source(Some("tunnel_addresses")).expect("target"),
            TargetSource::TunnelAddresses
        );
        assert_eq!(
            parse_target_source(Some("tunnels")).expect("target"),
            TargetSource::TunnelAddresses
        );
    }

    #[test]
    fn parse_extra_labels_accepts_equals_colon_and_csv() {
        let parsed = parse_extra_labels(&["env=prod,team:platform".to_string()]).expect("labels");
        assert_eq!(parsed.get("env").map(String::as_str), Some("prod"));
        assert_eq!(parsed.get("team").map(String::as_str), Some("platform"));
    }

    #[test]
    fn label_name_validation_matches_prometheus_shape() {
        assert!(is_valid_label_name("service_name"));
        assert!(is_valid_label_name("_meta"));
        assert!(!is_valid_label_name("9bad"));
        assert!(!is_valid_label_name("bad-name"));
    }

    #[test]
    fn bearer_token_parser_accepts_case_insensitive_scheme() {
        assert_eq!(extract_bearer_token("Bearer abc"), Some("abc"));
        assert_eq!(extract_bearer_token("bearer abc"), Some("abc"));
        assert_eq!(extract_bearer_token("Basic abc"), None);
    }

    #[test]
    fn monitoring_request_authorizes_query_header_and_bearer_tokens() {
        let empty = HeaderMap::new();
        // Fail-closed: with no metrics token configured the endpoint is NOT
        // public (see is_monitoring_request_authorized; changed in b965f755).
        assert!(!is_monitoring_request_authorized(&empty, None, None));
        assert!(is_monitoring_request_authorized(
            &empty,
            Some("token"),
            Some("token")
        ));
        assert!(!is_monitoring_request_authorized(
            &empty,
            Some("bad"),
            Some("token")
        ));

        let mut header = HeaderMap::new();
        header.insert(
            "x-piping-monitoring-token",
            HeaderValue::from_static("token"),
        );
        assert!(is_monitoring_request_authorized(
            &header,
            None,
            Some("token")
        ));

        let mut bearer = HeaderMap::new();
        bearer.insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer token"),
        );
        assert!(is_monitoring_request_authorized(
            &bearer,
            None,
            Some("token")
        ));
    }

    #[test]
    fn service_discovery_request_requires_token_unless_public_enabled() {
        let empty = HeaderMap::new();
        assert!(!is_service_discovery_request_authorized(
            &empty, None, None, false
        ));
        assert!(is_service_discovery_request_authorized(
            &empty, None, None, true
        ));

        let mut bearer = HeaderMap::new();
        bearer.insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer token"),
        );
        assert!(is_service_discovery_request_authorized(
            &bearer,
            None,
            Some("token"),
            false
        ));
        assert!(!is_service_discovery_request_authorized(
            &empty,
            Some("token"),
            Some("token"),
            false
        ));
    }
}
