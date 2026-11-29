//! Monitoring target rules: one match predicate over discovered hosts.
//!
//! A rule is AND across its fields and OR within each field's array; an absent
//! or empty array constrains nothing. The vocabulary is exactly the operator
//! contract — `kind`, `platform`, `tag_ids`, `role_id`, `site_id`, `tenant_id`,
//! `status` — and nothing else: there is no name/slug matcher and no selector
//! DSL. Unknown keys and wrong value types are rejected instead of being
//! ignored, so a stored rule can never silently match a wider estate.
//!
//! The predicate is *not* the playbook target selector: that one treats
//! `tag_ids` as ALL-of, while config contexts also resolve hierarchy bindings.
//! A monitoring rule matches the canonical discovery host row (same batch facts
//! the scrape render path uses) with tag OR semantics.

use serde_json::{Map, Value};
use uuid::Uuid;

use super::host::DiscoveryHost;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::IP_ADDRESS_DISCOVERY_KIND;
use piping_inventory_domain::inventory::domain::native::catalog::canonical_tag_ids;

/// Upper bound of materialized `rule -> rule_profile -> profile -> item ->
/// exporter` rows one read may resolve.
///
/// The whole read fails when the bound is exceeded: a truncated rule set must
/// never be presented as the effective monitoring target selection.
pub const MONITORING_TARGET_RULE_SOURCE_MAX: usize = 512;

/// Inventory host kind a rule may request. The values are the canonical
/// `hosts` CTE labels, not the manual assignment scope aliases.
///
/// `Service` is a host kind of its own, discovered from its service identity.
/// It is not a device or virtual machine carrying a service role, so a rule
/// naming it selects exactly the discovered service rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TargetRuleKind {
    Device,
    Service,
    VirtualMachine,
}

impl TargetRuleKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Service => "service",
            Self::VirtualMachine => "virtual_machine",
        }
    }

    /// Exact parse of the requested kind value.
    ///
    /// Aliases such as `vm` belong to manual assignment scopes and are refused
    /// here, so one rule document has exactly one reading.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "device" => Some(Self::Device),
            "service" => Some(Self::Service),
            "virtual_machine" => Some(Self::VirtualMachine),
            _ => None,
        }
    }
}

const MATCH_KEYS: [&str; 7] = [
    "kind",
    "platform",
    "tag_ids",
    "role_id",
    "site_id",
    "tenant_id",
    "status",
];

/// Validated target-rule match predicate.
///
/// Construction goes through [`TargetRuleMatch::parse`], which canonicalizes
/// every array (trimmed/lower-cased statuses, canonical UUID identities, sorted
/// and deduplicated). `Default` is the empty "match every discovered host"
/// predicate, which is what the table's `{}` default means.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetRuleMatch {
    kinds: Vec<TargetRuleKind>,
    platform_ids: Vec<Uuid>,
    tag_ids: Vec<String>,
    role_ids: Vec<Uuid>,
    site_ids: Vec<Uuid>,
    tenant_ids: Vec<Uuid>,
    statuses: Vec<String>,
}

impl TargetRuleMatch {
    /// Parse and canonicalize one stored or requested match object.
    ///
    /// # Errors
    ///
    /// [`AppError::Validation`] when the value is not a JSON object, names an
    /// unknown field, uses a non-array field value, or a canonical UUID/tag
    /// identity is invalid.
    pub fn parse(value: &Value) -> Result<Self, AppError> {
        let Some(object) = value.as_object() else {
            return Err(AppError::Validation(
                "target rule match must be a JSON object".into(),
            ));
        };
        for key in object.keys() {
            if !MATCH_KEYS.contains(&key.as_str()) {
                return Err(AppError::Validation(format!(
                    "target rule match has unknown field `{key}`"
                )));
            }
        }
        Ok(Self {
            kinds: parse_kinds(object.get("kind"))?,
            platform_ids: parse_identity_list(object.get("platform"), "platform")?,
            tag_ids: parse_tag_ids(object.get("tag_ids"))?,
            role_ids: parse_identity_list(object.get("role_id"), "role_id")?,
            site_ids: parse_identity_list(object.get("site_id"), "site_id")?,
            tenant_ids: parse_identity_list(object.get("tenant_id"), "tenant_id")?,
            statuses: parse_statuses(object.get("status"))?,
        })
    }

    /// Canonical JSON form: only constrained fields, canonical values, stable
    /// order. `parse` of the result returns an equal value.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        if !self.kinds.is_empty() {
            object.insert(
                "kind".to_string(),
                Value::Array(
                    self.kinds
                        .iter()
                        .map(|kind| Value::String(kind.as_str().to_string()))
                        .collect(),
                ),
            );
        }
        for (key, ids) in [
            ("platform", &self.platform_ids),
            ("role_id", &self.role_ids),
            ("site_id", &self.site_ids),
            ("tenant_id", &self.tenant_ids),
        ] {
            if !ids.is_empty() {
                object.insert(
                    key.to_string(),
                    Value::Array(ids.iter().map(|id| Value::String(id.to_string())).collect()),
                );
            }
        }
        if !self.tag_ids.is_empty() {
            object.insert(
                "tag_ids".to_string(),
                Value::Array(
                    self.tag_ids
                        .iter()
                        .map(|tag| Value::String(tag.clone()))
                        .collect(),
                ),
            );
        }
        if !self.statuses.is_empty() {
            object.insert(
                "status".to_string(),
                Value::Array(
                    self.statuses
                        .iter()
                        .map(|status| Value::String(status.clone()))
                        .collect(),
                ),
            );
        }
        Value::Object(object)
    }

    /// AND across fields, OR within each field.
    #[must_use]
    pub fn matches(&self, host: &DiscoveryHost) -> bool {
        let mut fields = None;
        self.evaluate(host, &mut fields)
    }

    /// Per-field explanation of one host: the overall verdict plus every
    /// constrained field whose canonical rule values intersect the host.
    ///
    /// Fields keep the canonical match-key order and echo only rule values the
    /// host actually carries, so an absent host fact never matches a
    /// constrained field. Unconstrained fields are omitted. The verdict is the
    /// same value [`Self::matches`] returns; both run through one evaluator.
    #[must_use]
    pub fn explain(&self, host: &DiscoveryHost) -> (bool, Vec<TargetRuleFieldMatch>) {
        let mut fields = Some(Vec::new());
        let matched = self.evaluate(host, &mut fields);
        (matched, fields.unwrap_or_default())
    }

    /// The single predicate owner behind matching and explaining.
    ///
    /// `fields` is `None` on the match-only path, so no detail vector is
    /// allocated per host there; the field tests themselves are shared.
    fn evaluate(
        &self,
        host: &DiscoveryHost,
        fields: &mut Option<Vec<TargetRuleFieldMatch>>,
    ) -> bool {
        // An address row is never a rule candidate. It enters the discovery
        // read model only because an operator stored an `ip_address`
        // assignment for that exact row, and an unconstrained (or
        // tenant/status-only) rule must not turn that explicit choice into a
        // wide address selection. Manual IP scoping is decided by the
        // assignment scope, not here.
        if host.kind == IP_ADDRESS_DISCOVERY_KIND {
            return false;
        }

        let mut matched = true;

        if !self.kinds.is_empty() {
            let hit = self.kinds.iter().any(|kind| kind.as_str() == host.kind);
            matched &= hit;
            if hit && let Some(fields) = fields.as_mut() {
                fields.push(TargetRuleFieldMatch {
                    field: "kind",
                    matched_values: self
                        .kinds
                        .iter()
                        .copied()
                        .map(TargetRuleKind::as_str)
                        .filter(|kind| *kind == host.kind.as_str())
                        .map(str::to_string)
                        .collect(),
                });
            }
        }

        matched &= intersect_identities(&self.platform_ids, host.platform_id, "platform", fields);
        matched &= intersect_tags(&self.tag_ids, &host.tags, fields);
        matched &= intersect_identities(&self.role_ids, host.role_id, "role_id", fields);
        matched &= intersect_identities(&self.site_ids, host.site_id, "site_id", fields);
        matched &= intersect_identities(&self.tenant_ids, host.tenant_id, "tenant_id", fields);
        matched &= intersect_statuses(&self.statuses, host.status.as_deref(), fields);

        matched
    }
}

/// One constrained field whose canonical rule values intersect the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetRuleFieldMatch {
    /// Canonical match key: `kind`, `platform`, `tag_ids`, `role_id`,
    /// `site_id`, `tenant_id` or `status`.
    pub field: &'static str,
    /// Rule values, in their canonical form, that the host carries.
    pub matched_values: Vec<String>,
}

/// The rule that selected a profile, kept beside the assignment row it
/// produced.
///
/// The effective assignment row is derived, never persisted as a manual
/// assignment: `scope_type = 'rule'` plus this source identifies it, and the
/// manual assignment table keeps no rule row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSource {
    pub rule_id: Uuid,
    pub match_: TargetRuleMatch,
}

fn parse_array<'a>(value: Option<&'a Value>, key: &str) -> Result<Option<&'a [Value]>, AppError> {
    match value {
        None => Ok(None),
        Some(Value::Array(items)) => Ok(Some(items)),
        Some(_) => Err(AppError::Validation(format!(
            "target rule match `{key}` must be an array"
        ))),
    }
}

fn parse_kinds(value: Option<&Value>) -> Result<Vec<TargetRuleKind>, AppError> {
    let Some(items) = parse_array(value, "kind")? else {
        return Ok(Vec::new());
    };
    let mut kinds = Vec::with_capacity(items.len());
    for item in items {
        let raw = item.as_str().ok_or_else(|| {
            AppError::Validation("target rule match `kind` must use string values".into())
        })?;
        let kind = TargetRuleKind::parse(raw).ok_or_else(|| {
            AppError::Validation(format!(
                "target rule match `kind` must be `device`, `service` or `virtual_machine`, not `{raw}`"
            ))
        })?;
        kinds.push(kind);
    }
    kinds.sort_unstable();
    kinds.dedup();
    Ok(kinds)
}

fn parse_identity_list(value: Option<&Value>, key: &str) -> Result<Vec<Uuid>, AppError> {
    let Some(items) = parse_array(value, key)? else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let raw = item.as_str().ok_or_else(|| {
            AppError::Validation(format!(
                "target rule match `{key}` must use canonical UUID strings"
            ))
        })?;
        let id = Uuid::parse_str(raw).map_err(|_| {
            AppError::Validation(format!(
                "target rule match `{key}` must use canonical UUID strings"
            ))
        })?;
        if id.to_string() != raw {
            return Err(AppError::Validation(format!(
                "target rule match `{key}` must use canonical lowercase UUID strings"
            )));
        }
        ids.push(id);
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

fn parse_tag_ids(value: Option<&Value>) -> Result<Vec<String>, AppError> {
    let Some(items) = parse_array(value, "tag_ids")? else {
        return Ok(Vec::new());
    };
    let mut tags = Vec::with_capacity(items.len());
    for item in items {
        let raw = item.as_str().ok_or_else(|| {
            AppError::Validation("target rule match `tag_ids` must use string values".into())
        })?;
        tags.push(raw.to_string());
    }
    // Canonical membership identity is owned by the inventory catalog helper.
    canonical_tag_ids(&mut tags)?;
    Ok(tags)
}

fn parse_statuses(value: Option<&Value>) -> Result<Vec<String>, AppError> {
    let Some(items) = parse_array(value, "status")? else {
        return Ok(Vec::new());
    };
    let mut statuses = Vec::with_capacity(items.len());
    for item in items {
        let raw = item.as_str().ok_or_else(|| {
            AppError::Validation("target rule match `status` must use string values".into())
        })?;
        let status = raw.trim().to_ascii_lowercase();
        if status.is_empty() {
            return Err(AppError::Validation(
                "target rule match `status` values must not be empty".into(),
            ));
        }
        statuses.push(status);
    }
    statuses.sort_unstable();
    statuses.dedup();
    Ok(statuses)
}

/// Typed identity membership: OR within the field, and a `None` host identity
/// never matches a constrained field.
fn intersect_identities(
    rule_ids: &[Uuid],
    host_id: Option<Uuid>,
    field: &'static str,
    fields: &mut Option<Vec<TargetRuleFieldMatch>>,
) -> bool {
    if rule_ids.is_empty() {
        return true;
    }
    let Some(host_id) = host_id.filter(|host_id| rule_ids.contains(host_id)) else {
        return false;
    };
    if let Some(fields) = fields.as_mut() {
        fields.push(TargetRuleFieldMatch {
            field,
            matched_values: vec![host_id.to_string()],
        });
    }
    true
}

/// Tag membership is OR: the host needs at least one requested tag.
fn intersect_tags(
    rule_tags: &[String],
    host_tags: &[String],
    fields: &mut Option<Vec<TargetRuleFieldMatch>>,
) -> bool {
    if rule_tags.is_empty() {
        return true;
    }
    let matched_values = rule_tags
        .iter()
        .filter(|tag| host_tags.contains(*tag))
        .cloned()
        .collect::<Vec<_>>();
    if matched_values.is_empty() {
        return false;
    }
    if let Some(fields) = fields.as_mut() {
        fields.push(TargetRuleFieldMatch {
            field: "tag_ids",
            matched_values,
        });
    }
    true
}

/// Compare against the status the discovery CTE already canonicalized
/// (`NULLIF(lower(trim(status)), '')`); the same canonicalization is applied
/// here so a host built outside the repository still compares equal.
fn intersect_statuses(
    rule_statuses: &[String],
    host_status: Option<&str>,
    fields: &mut Option<Vec<TargetRuleFieldMatch>>,
) -> bool {
    if rule_statuses.is_empty() {
        return true;
    }
    let host_status = host_status
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    let Some(host_status) = host_status else {
        return false;
    };
    let matched_values = rule_statuses
        .iter()
        .filter(|status| **status == host_status)
        .cloned()
        .collect::<Vec<_>>();
    if matched_values.is_empty() {
        return false;
    }
    if let Some(fields) = fields.as_mut() {
        fields.push(TargetRuleFieldMatch {
            field: "status",
            matched_values,
        });
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::host::sample_host;

    fn rule(value: Value) -> TargetRuleMatch {
        TargetRuleMatch::parse(&value).expect("valid match")
    }

    fn host_with_tag(tag: &str) -> DiscoveryHost {
        let mut host = sample_host();
        host.tags = vec![tag.to_string()];
        host
    }

    const TAG_A: &str = "018f0f2a-0000-7000-8000-00000000000a";
    const TAG_B: &str = "018f0f2a-0000-7000-8000-00000000000b";

    #[test]
    fn empty_match_constrains_nothing() {
        assert!(rule(serde_json::json!({})).matches(&sample_host()));
        assert!(
            rule(serde_json::json!({
                "kind": [],
                "platform": [],
                "tag_ids": [],
                "status": []
            }))
            .matches(&sample_host())
        );
    }

    #[test]
    fn address_rows_are_never_rule_candidates() {
        let mut host = sample_host();
        host.kind = "ip_address".to_string();
        assert!(
            !rule(serde_json::json!({})).matches(&host),
            "an unconstrained rule must not select an explicitly scoped address"
        );
        assert!(
            !rule(serde_json::json!({"status": ["active"]})).matches(&host),
            "a status-only rule must not select an address either"
        );
    }

    #[test]
    fn kind_is_or_within_the_field() {
        let match_ = rule(serde_json::json!({"kind": ["device", "virtual_machine"]}));
        assert!(match_.matches(&sample_host()));
        let only_device = rule(serde_json::json!({"kind": ["device"]}));
        assert!(!only_device.matches(&sample_host()));
    }

    fn service_host() -> DiscoveryHost {
        let mut host = sample_host();
        host.kind = "service".to_string();
        host
    }

    #[test]
    fn every_kind_round_trips_through_its_canonical_label() {
        for kind in [
            TargetRuleKind::Device,
            TargetRuleKind::Service,
            TargetRuleKind::VirtualMachine,
        ] {
            assert_eq!(
                TargetRuleKind::parse(kind.as_str()),
                Some(kind),
                "`{}` must parse back to its own variant",
                kind.as_str()
            );
        }
    }

    #[test]
    fn service_kind_is_canonical_in_the_match_document() {
        let match_ = rule(serde_json::json!({
            "kind": ["virtual_machine", "service", "device", "service"]
        }));
        let json = match_.to_json();
        assert_eq!(
            json,
            serde_json::json!({"kind": ["device", "service", "virtual_machine"]})
        );
        assert_eq!(TargetRuleMatch::parse(&json).expect("round trip"), match_);
    }

    #[test]
    fn service_kind_selects_service_hosts_only() {
        let service = rule(serde_json::json!({"kind": ["service"]}));
        assert!(service.matches(&service_host()));
        assert!(!service.matches(&sample_host()), "sample host is a VM");

        let device_or_vm = rule(serde_json::json!({"kind": ["device", "virtual_machine"]}));
        assert!(!device_or_vm.matches(&service_host()));

        // A service row goes through the same AND/OR engine as any other kind.
        let by_tag = rule(serde_json::json!({"kind": ["service"], "tag_ids": [TAG_A]}));
        assert!(!by_tag.matches(&service_host()), "AND requires the tag too");
        let mut tagged = service_host();
        tagged.tags = vec![TAG_A.to_string()];
        assert!(by_tag.matches(&tagged));
    }

    #[test]
    fn service_kind_explain_shares_the_match_verdict() {
        let match_ = rule(serde_json::json!({"kind": ["service", "device"]}));
        let host = service_host();
        let (matched, fields) = match_.explain(&host);
        assert_eq!(matched, match_.matches(&host), "one evaluator, one verdict");
        assert_eq!(
            fields,
            vec![TargetRuleFieldMatch {
                field: "kind",
                matched_values: vec!["service".to_string()],
            }]
        );
    }

    #[test]
    fn unknown_kind_values_are_rejected_including_service_aliases() {
        for invalid in [
            serde_json::json!({"kind": ["svc"]}),
            serde_json::json!({"kind": ["services"]}),
            serde_json::json!({"kind": ["Service"]}),
            serde_json::json!({"kind": ["service "]}),
        ] {
            assert!(
                TargetRuleMatch::parse(&invalid).is_err(),
                "must reject {invalid}"
            );
        }
    }

    #[test]
    fn tags_are_or_within_the_field() {
        let match_ = rule(serde_json::json!({"tag_ids": [TAG_A, TAG_B]}));
        assert!(match_.matches(&host_with_tag(TAG_B)));
        assert!(!match_.matches(&host_with_tag("018f0f2a-0000-7000-8000-00000000000c")));
        let mut untagged = sample_host();
        untagged.tags.clear();
        assert!(!match_.matches(&untagged));
    }

    #[test]
    fn fields_are_anded_together() {
        let match_ = rule(serde_json::json!({
            "kind": ["device"],
            "status": ["active"]
        }));
        assert!(!match_.matches(&sample_host()), "sample host is a VM");
    }

    #[test]
    fn platform_and_scope_identities_are_typed_uuids() {
        let platform = Uuid::from_u128(7);
        let match_ = rule(serde_json::json!({"platform": [platform.to_string()]}));
        let mut host = sample_host();
        host.platform_id = Some(platform);
        assert!(match_.matches(&host));
        host.platform_id = None;
        assert!(!match_.matches(&host));

        let site = Uuid::from_u128(9);
        let match_ = rule(
            serde_json::json!({"site_id": [site.to_string()], "tenant_id": [site.to_string()]}),
        );
        let mut host = sample_host();
        host.site_id = Some(site);
        assert!(!match_.matches(&host), "AND requires the tenant too");
        host.tenant_id = Some(site);
        assert!(match_.matches(&host));

        let role = Uuid::from_u128(11);
        let match_ = rule(serde_json::json!({"role_id": [role.to_string()]}));
        let mut host = sample_host();
        host.role_id = Some(role);
        assert!(match_.matches(&host));
    }

    #[test]
    fn status_is_trimmed_and_lower_cased_on_both_sides() {
        let match_ = rule(serde_json::json!({"status": [" Active "]}));
        let mut host = sample_host();
        host.status = Some("ACTIVE".to_string());
        assert!(match_.matches(&host));
        host.status = None;
        assert!(!match_.matches(&host));
    }

    #[test]
    fn unknown_fields_and_wrong_types_are_rejected() {
        for invalid in [
            serde_json::json!({"name": ["db-01"]}),
            serde_json::json!({"kind": "device"}),
            serde_json::json!({"kind": ["vm"]}),
            serde_json::json!({"platform": [1]}),
            serde_json::json!({"platform": ["not-a-uuid"]}),
            serde_json::json!({"tag_ids": ["not-a-uuid"]}),
            serde_json::json!({"role_id": ["018f0f2a-0000-7000-8000-00000000000A"]}),
            serde_json::json!({"status": ["  "]}),
            serde_json::json!({"status": [null]}),
            Value::Array(Vec::new()),
        ] {
            assert!(
                TargetRuleMatch::parse(&invalid).is_err(),
                "must reject {invalid}"
            );
        }
    }

    #[test]
    fn canonical_json_round_trips_deterministically() {
        let match_ = rule(serde_json::json!({
            "tag_ids": [TAG_B, TAG_A, TAG_B],
            "status": ["Active", "active"],
            "kind": ["virtual_machine", "device", "device"]
        }));
        let json = match_.to_json();
        assert_eq!(
            json,
            serde_json::json!({
                "kind": ["device", "virtual_machine"],
                "tag_ids": [TAG_A, TAG_B],
                "status": ["active"]
            })
        );
        assert_eq!(TargetRuleMatch::parse(&json).expect("round trip"), match_);
    }

    #[test]
    fn explain_echoes_only_canonical_rule_values_that_intersect_the_host() {
        let match_ = rule(serde_json::json!({
            "kind": ["device", "virtual_machine"],
            "tag_ids": [TAG_A, TAG_B],
            "status": ["Active"]
        }));
        let (matched, fields) = match_.explain(&host_with_tag(TAG_A));
        assert!(matched);
        assert_eq!(
            fields,
            vec![
                TargetRuleFieldMatch {
                    field: "kind",
                    matched_values: vec!["virtual_machine".to_string()],
                },
                TargetRuleFieldMatch {
                    field: "tag_ids",
                    matched_values: vec![TAG_A.to_string()],
                },
                TargetRuleFieldMatch {
                    field: "status",
                    matched_values: vec!["active".to_string()],
                },
            ]
        );
    }

    #[test]
    fn explain_omits_absent_host_facts_and_failing_fields() {
        let match_ = rule(serde_json::json!({
            "site_id": [Uuid::from_u128(9).to_string()],
            "kind": ["virtual_machine"]
        }));
        let (matched, fields) = match_.explain(&sample_host());
        assert!(!matched);
        assert_eq!(
            fields,
            vec![TargetRuleFieldMatch {
                field: "kind",
                matched_values: vec!["virtual_machine".to_string()],
            }],
            "a matching kind is explained, but the absent site identity is not"
        );

        let mut host = sample_host();
        host.site_id = Some(Uuid::from_u128(9));
        let (matched, fields) = match_.explain(&host);
        assert!(matched);
        assert_eq!(
            fields,
            vec![
                TargetRuleFieldMatch {
                    field: "kind",
                    matched_values: vec!["virtual_machine".to_string()],
                },
                TargetRuleFieldMatch {
                    field: "site_id",
                    matched_values: vec![Uuid::from_u128(9).to_string()],
                },
            ]
        );
    }

    #[test]
    fn explain_of_an_empty_rule_is_the_whole_visible_host() {
        let (matched, fields) = rule(serde_json::json!({})).explain(&sample_host());
        assert!(matched);
        assert!(fields.is_empty());
    }
}
